// SPDX-License-Identifier: GPL-3.0-or-later
//! One Trash, on the main drive (P2bm; Kyle, Dec 9, 2026).
//!
//! Delete on any local drive puts the item in the home trash,
//! `$XDG_DATA_HOME/Trash`, never in a drive's own `.Trash-<uid>`: that kept a
//! second drive full after a delete (P2bl's Dec 8 log). An item on the home
//! trash's filesystem still goes through GIO's `trash()`, a rename. An item on
//! any other local filesystem is copied into the home trash and then removed
//! from its drive, after the copy is checked. The Trash Specification 1.0
//! allows the home trash for any file; its `Path` is then absolute.
//!
//! The same checked removal ends a move between drives (Kyle, Dec 9: the
//! originals are removed after a checked copy, no longer trashed) and a
//! restore or undo that copies an item back to another drive.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::durable::{self, flush};
use super::journal::{JobItem, SourceStamp};
use super::{CopyStop, Reporter, access, copy_tree_with, log_event, rename_own, trashinfo};
use crate::admin::Scope;

/// The longest file name, in bytes. The `.trashinfo` name adds ten.
const MAX_NAME_BYTES: usize = 255;
const INFO_SUFFIX: &str = ".trashinfo";

/// The home trash.
pub(super) fn home_trash() -> PathBuf {
    glib::user_data_dir().join("Trash")
}

/// The device of `path`, or of its nearest existing ancestor.
pub(super) fn device_near(path: &Path) -> Option<u64> {
    path.ancestors()
        .find_map(|ancestor| fs::metadata(ancestor).ok())
        .map(|metadata| metadata.dev())
}

/// Where Delete puts an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// GIO's `trash()`: the home trash by a rename, an administrator
    /// location's rules, or a network location's own.
    Gio,
    /// Copied into the home trash, then removed from its drive.
    Home,
}

/// The rule, with the facts looked up. GIO's `trash()` uses the home trash
/// only for an item on the home folder's filesystem (`glocalfile.c`
/// compares with `$HOME`'s device), and only a rename gets it there. So the
/// user's own items go through GIO only when they share a filesystem with
/// both the home folder and the home trash; every other one is copied into
/// the home trash. On Gimbal OS that includes `~/.cache`, its own btrfs
/// subvolume, where GIO refused with "Trashing on system internal mounts is
/// not supported". A GVfs network location (its FUSE folder) is left to GIO.
pub(super) fn route_for(
    scope: Scope,
    item_device: Option<u64>,
    home_device: Option<u64>,
    trash_device: Option<u64>,
    network: bool,
) -> Route {
    match (scope, item_device) {
        (Scope::User, Some(item))
            if !network && (Some(item) != home_device || Some(item) != trash_device) =>
        {
            Route::Home
        }
        _ => Route::Gio,
    }
}

/// Where Delete puts `path`.
pub(super) fn route(path: &Path, scope: Scope) -> Route {
    let device = |path: &Path| fs::symlink_metadata(path).ok().map(|item| item.dev());
    route_from(path, scope, device)
}

/// Where Delete puts what is in `folder`.
pub(super) fn route_in(folder: &Path, scope: Scope) -> Route {
    route_from(folder, scope, device_near)
}

fn route_from(path: &Path, scope: Scope, device: impl Fn(&Path) -> Option<u64>) -> Route {
    if scope != Scope::User {
        return Route::Gio;
    }
    let item = device(path);
    let network = path.starts_with(glib::user_runtime_dir().join("gvfs"));
    route_for(
        scope,
        item,
        device_near(&glib::home_dir()),
        device_near(&home_trash()),
        network,
    )
}

/// A name reserved in the home trash for one item from another drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Reserved {
    /// Its place in `Trash/files`.
    pub(super) entry: PathBuf,
    /// Its `.trashinfo`, which is the reservation.
    pub(super) info: PathBuf,
    /// Where the copy is written before it's moved to `entry`.
    pub(super) staging: PathBuf,
}

/// The folder copies are written to before they're moved into
/// `Trash/files`, so the Trash never lists a half-copied item (P2bn).
pub(super) fn staging_folder(trash: &Path) -> PathBuf {
    trash.join(".gimbal-part")
}

/// Put `path` in the home trash by a copy (or a rename, when the filesystem
/// allows one after all) and return its `files/` entry. A failure or a
/// cancel before the original is removed leaves the original untouched and
/// nothing of it in the trash. A job does the same steps for many items at
/// once (`batch`).
pub(super) fn trash_to_home(
    path: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> Result<PathBuf, CopyStop> {
    let reserved = reserve_for(path).map_err(CopyStop::failed)?;
    // The job's record doesn't know this name, so a resume can't continue it.
    let note = reporter.partial_note.take();
    let copied = reserved.copy(path, reporter, cancellable, false);
    reporter.partial_note = note;
    if copied? == Copied::Renamed {
        return Ok(reserved.entry);
    }
    // P2bn: on disk before it's put in the Trash and the original goes.
    flush(&reserved.staging);
    reserved.place(path).map_err(CopyStop::failed)?;
    flush(&reserved.entry);
    reserved
        .remove_original(path, true)
        .map_err(CopyStop::failed)?;
    Ok(reserved.entry)
}

/// Reserve a name in the home trash for `path`, which is on another drive.
pub(super) fn reserve_for(path: &Path) -> Result<Reserved, String> {
    let item = fs::symlink_metadata(path).map_err(|error| format!("it can't be read: {error}"))?;
    if item.is_dir() && path.parent().and_then(device_near) != Some(item.dev()) {
        return Err("it's the top folder of a drive, so it can't go to the Trash".to_string());
    }
    let trash = home_trash();
    make_trash_folders(&trash)?;
    let (name, info) = reserve(&trash, path)?;
    Ok(Reserved {
        entry: trash.join("files").join(&name),
        staging: staging_folder(&trash).join(&name),
        info,
    })
}

/// Where an item is after [`Reserved::copy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Copied {
    /// In `Trash/files`: a rename was possible after all.
    Renamed,
    /// Copied to the staging folder; the original is untouched.
    Staged,
}

impl Reserved {
    /// Copy `path` to the staging folder. On a failure or a cancel, what was
    /// copied and the reservation are removed, unless the job is stopped
    /// because the app is closing: a resume continues it.
    pub(super) fn copy(
        &self,
        path: &Path,
        reporter: &mut Reporter<'_>,
        cancellable: Option<&gio::Cancellable>,
        resume: bool,
    ) -> Result<Copied, CopyStop> {
        match fs::rename(path, &self.entry) {
            Ok(()) => return Ok(Copied::Renamed),
            Err(error) if error.kind() == ErrorKind::CrossesDevices => {}
            Err(error) => {
                self.release();
                return Err(CopyStop::failed(format!(
                    "it couldn't be moved to the Trash: {error}"
                )));
            }
        }
        log_event(&format!(
            "trash: copying {} to the Trash on the main drive",
            path.display()
        ));
        let copied = copy_tree_with(
            path,
            &self.staging,
            reporter,
            Scope::User,
            Scope::User,
            cancellable,
            resume,
        );
        let Err(stop) = copied else {
            return Ok(Copied::Staged);
        };
        if !(stop.cancelled && reporter.kept_for_next_time()) {
            discard(&self.staging, &self.info);
        }
        log_event(&format!(
            "trash: copy of {} stopped, the original is untouched: {}",
            path.display(),
            stop.why
        ));
        // Nothing of it stays, so nothing `arrived`.
        Err(CopyStop {
            why: match stop.cancelled {
                true => "cancelled; it was left where it was".to_string(),
                false => format!(
                    "it couldn't be copied to the Trash, so it was left where it was: {}",
                    stop.why
                ),
            },
            cancelled: stop.cancelled,
            ..CopyStop::failed("")
        })
    }

    /// Move the staging copy, which is on disk, into `Trash/files`.
    pub(super) fn place(&self, path: &Path) -> Result<(), String> {
        rename_own(&self.staging, &self.entry).map_err(|error| {
            discard(&self.staging, &self.info);
            format!(
                "it couldn't be copied to the Trash, so it was left where it was: it couldn't \
                 be put in the Trash: {error} ({})",
                path.display()
            )
        })
    }

    /// The checked removal of the original, once its copy is in the Trash. A
    /// copy that doesn't match is only discarded when it's `fresh`, made whole
    /// by this run: after an interruption, part of the original may already be
    /// gone, and the copy in the Trash is then the only one.
    pub(super) fn remove_original(&self, path: &Path, fresh: bool) -> Result<(), String> {
        match remove_after_copy(path, &self.entry) {
            Ok(()) => Ok(()),
            Err(Removal::Mismatch(why)) if !fresh => Err(format!(
                "the copy in the Trash didn't match it ({why}), so both are kept"
            )),
            Err(Removal::Mismatch(why)) => {
                discard(&self.entry, &self.info);
                Err(format!(
                    "the copy in the Trash didn't match it ({why}), so it was left where it was"
                ))
            }
            Err(Removal::Partial(why)) => Err(format!(
                "it was copied to the Trash, but part of it couldn't be removed from its drive: \
                 {why}"
            )),
        }
    }

    /// Give back a reservation nothing was copied for.
    pub(super) fn release(&self) {
        let _ = fs::remove_file(&self.info);
    }
}

/// How far an interrupted delete from another drive had got, once its copy is
/// whole.
pub(super) enum Resumed {
    /// It's in the Trash and nowhere else.
    Done(PathBuf),
    /// Its copy is in the staging folder, or `placed` in `Trash/files`, and
    /// its original is still there.
    Copied { reserved: Reserved, placed: bool },
}

/// Continue an interrupted delete from another drive (P2bn): finish its copy
/// where it stopped. What is left is what a running job does too.
pub(super) fn resume_trash(
    item: &JobItem,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> Result<Resumed, CopyStop> {
    let gone = fs::symlink_metadata(&item.source).is_err();
    let (Some(entry), Some(info), Some(staging)) = (&item.target, &item.trash_info, &item.staging)
    else {
        // Interrupted before the trash name was reserved: start it again,
        // unless a rename had put it in the Trash already.
        if gone && let Some(entry) = super::trashed_entry(&item.source) {
            return Ok(Resumed::Done(entry));
        }
        return trash_to_home(&item.source, reporter, cancellable).map(Resumed::Done);
    };
    let reserved = Reserved {
        entry: entry.clone(),
        info: info.clone(),
        staging: staging.clone(),
    };
    let placed = fs::symlink_metadata(entry).is_ok();
    match (placed, gone) {
        // The removal had finished; only the record hadn't caught up.
        (true, true) => Ok(Resumed::Done(entry.clone())),
        (true, false) => Ok(Resumed::Copied {
            reserved,
            placed: true,
        }),
        // The original was removed, so the copy was complete: only its move
        // into `Trash/files` didn't reach the disk.
        (false, true) if fs::symlink_metadata(staging).is_ok() => {
            rename_own(staging, entry).map_err(|error| {
                CopyStop::failed(format!("it couldn't be put in the Trash: {error}"))
            })?;
            flush(entry);
            Ok(Resumed::Done(entry.clone()))
        }
        (false, true) => Err(CopyStop::failed(
            "it's gone from its drive, and its copy never reached the Trash",
        )),
        (false, false) => match reserved.copy(&item.source, reporter, cancellable, true)? {
            Copied::Renamed => Ok(Resumed::Done(entry.clone())),
            Copied::Staged => Ok(Resumed::Copied {
                reserved,
                placed: false,
            }),
        },
    }
}

/// Clean Up after an interrupted delete (P2bn): remove Gimbal's own partial
/// copy and an unused trash reservation. A copy that had reached
/// `Trash/files` is complete and stays there as a normal Trash item, since
/// the original may already be partly removed.
pub(super) fn clean_up_trash(item: &JobItem) {
    let (Some(entry), Some(info), Some(staging)) = (&item.target, &item.trash_info, &item.staging)
    else {
        return;
    };
    if fs::symlink_metadata(entry).is_err() {
        // A file being copied is under its hidden partial name inside the
        // staging folder (`durable`); a folder is under its own name.
        let _ = fs::remove_file(super::durable::part_path(staging));
        discard(staging, info);
    }
}

/// `Trash`, `Trash/files` and `Trash/info`, private to the user.
fn make_trash_folders(trash: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    for folder in [
        trash.join("files"),
        trash.join("info"),
        staging_folder(trash),
    ] {
        builder
            .create(&folder)
            .map_err(|error| format!("the Trash folder can't be made: {error}"))?;
    }
    hold(&staging_folder(trash));
    Ok(())
}

/// Keep another Gimbal Files from clearing the staging folder while this one
/// uses it: a lock on the folder, which ends with the process.
fn hold(staging: &Path) {
    static HELD: OnceLock<Option<fs::File>> = OnceLock::new();
    HELD.get_or_init(|| {
        let folder = fs::File::open(staging).ok()?;
        folder.lock_shared().ok()?;
        Some(folder)
    });
}

/// Clear what a killed Gimbal Files left in the staging folder that no job's
/// record knows: a Replace, a restore or an undo was taking it to the Trash.
/// `recorded` are the copies there that a resume needs.
///
/// No original is removed before its copy has left this folder. So a piece of
/// a file is of no use, and neither is a copy whose original is still the
/// same. A copy that is nowhere else goes into the Trash.
pub(super) fn clear_leftovers(recorded: &HashSet<PathBuf>) {
    let trash = home_trash();
    let folder = staging_folder(&trash);
    if fs::read_dir(&folder).map_or(true, |mut left| left.next().is_none()) {
        return;
    }
    // Held by another Gimbal Files that is copying there.
    let Ok(lock) = fs::File::open(&folder) else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    let infos = fs::read_dir(trash.join("info")).into_iter().flatten();
    for info in infos.flatten().map(|info| info.path()) {
        let Some(name) = info
            .file_name()
            .and_then(|name| name.as_encoded_bytes().strip_suffix(INFO_SUFFIX.as_bytes()))
            .map(OsStr::from_bytes)
        else {
            continue;
        };
        let (entry, staging) = (trash.join("files").join(name), folder.join(name));
        let part = durable::part_path(&staging);
        let there = |path: &Path| fs::symlink_metadata(path).ok();
        // Most names have nothing here: they are in the Trash, or another
        // program has just reserved them.
        if there(&staging).or(there(&part)).is_none()
            || there(&entry).is_some()
            || recorded.contains(&staging)
        {
            continue;
        }
        let Some(original) = fs::read_to_string(&info)
            .ok()
            .and_then(|text| trashinfo::parse(&text).ok())
            .map(|info| trashinfo::resolve_original(&trash, &trash, &info.path))
        else {
            continue;
        };
        let is_elsewhere = match there(&staging) {
            None => true,
            Some(copy) if copy.is_dir() => there(&original).is_some(),
            Some(_) => compare(&staging, &original).is_ok(),
        };
        if !is_elsewhere && !original.parent().is_some_and(Path::is_dir) {
            // Its drive isn't there to look.
            continue;
        }
        let _ = fs::remove_file(&part);
        let done = match is_elsewhere {
            true => {
                discard(&staging, &info);
                "cleared an unfinished copy of".to_string()
            }
            false => match rename_own(&staging, &entry) {
                Ok(()) => "put in the Trash the only copy of".to_string(),
                Err(error) => format!("couldn't be put in the Trash ({error}), a copy of"),
            },
        };
        log_event(&format!("trash: {done} {}", original.display()));
    }
}

/// The name an item gets in the trash: its own, then `name.2`, `name.3`…
pub(super) fn candidate_name(name: &OsStr, number: usize) -> OsString {
    let mut candidate = name.to_os_string();
    if number > 1 {
        candidate.push(format!(".{number}"));
    }
    candidate
}

/// Reserve a name by creating its `.trashinfo` with `O_EXCL`, as the
/// specification asks: the info file is the reservation.
fn reserve(trash: &Path, original: &Path) -> Result<(OsString, PathBuf), String> {
    let name = original
        .file_name()
        .ok_or_else(|| "it has no name".to_string())?;
    let date =
        trashinfo::DeletionDate::now().ok_or_else(|| "the local time can't be read".to_string())?;
    let text = trashinfo::format(original, &date);

    for number in 1..=10_000 {
        let candidate = candidate_name(name, number);
        if candidate.len() + INFO_SUFFIX.len() > MAX_NAME_BYTES {
            return Err("its name is too long for the Trash".to_string());
        }
        if fs::symlink_metadata(trash.join("files").join(&candidate)).is_ok() {
            continue;
        }
        let mut info_name = candidate.clone();
        info_name.push(INFO_SUFFIX);
        let info = trash.join("info").join(info_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&info)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(text.as_bytes()) {
                    let _ = fs::remove_file(&info);
                    return Err(format!("the Trash's record can't be written: {error}"));
                }
                return Ok((candidate, info));
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("the Trash's record can't be written: {error}")),
        }
    }
    Err("the Trash has too many items with this name".to_string())
}

/// Remove Gimbal's own partial copy in the trash and its record.
fn discard(entry: &Path, info: &Path) {
    if let Err(error) = remove_copy(entry)
        && error.kind() != ErrorKind::NotFound
    {
        log_event(&format!(
            "trash: the partial copy {} couldn't be removed: {error}",
            entry.display()
        ));
    }
    let _ = fs::remove_file(info);
}

/// Why a checked removal didn't remove everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Removal {
    /// The copy differs from the source; nothing was removed.
    Mismatch(String),
    /// The copy matched, but removing the source stopped part way.
    Partial(String),
}

/// Remove `src` after a copy to `dst`, only when every entry of `src` is in
/// `dst` with the same kind, regular files with the same size and time (or,
/// when the times differ, the same contents) and symlinks with the same
/// target. Only what was compared goes: a file that another program saved or
/// changed in the meantime stays where it is, and is named. This is the one
/// place outside the Trash page's commands, and Delete Permanently after the
/// no-room question, where a user's file is removed: a move's originals, a
/// trashed item's original after its copy into the home trash, and a trash
/// entry after its copy back.
pub(super) fn remove_after_copy(src: &Path, dst: &Path) -> Result<(), Removal> {
    let checked = compare(src, dst).map_err(Removal::Mismatch)?;
    remove_checked(&checked).map_err(Removal::Partial)
}

/// One entry of an original that is in its copy too.
#[derive(Debug)]
pub(super) struct Checked {
    path: PathBuf,
    is_folder: bool,
    /// Its device and inode, and its size and times, from before it was
    /// compared.
    id: (u64, u64),
    stamp: SourceStamp,
}

impl Checked {
    fn new(path: &Path, metadata: &fs::Metadata) -> Self {
        Self {
            path: path.to_path_buf(),
            is_folder: metadata.is_dir(),
            id: (metadata.dev(), metadata.ino()),
            stamp: SourceStamp::of(metadata),
        }
    }
}

/// Every entry of `src`, contents before their folder, when `dst` holds all of
/// them (see `remove_after_copy`); otherwise what differs.
pub(super) fn compare(src: &Path, dst: &Path) -> Result<Vec<Checked>, String> {
    let mut checked = Vec::new();
    compare_entry(src, dst, &mut checked)?;
    Ok(checked)
}

fn compare_entry(src: &Path, dst: &Path, checked: &mut Vec<Checked>) -> Result<(), String> {
    let shown = || dst.display().to_string();
    let source = fs::symlink_metadata(src)
        .map_err(|error| format!("{} can't be read: {error}", src.display()))?;
    let Ok(copy) = fs::symlink_metadata(dst) else {
        return Err(format!("{} is missing from the copy", shown()));
    };
    let (kind, copy_kind) = (source.file_type(), copy.file_type());

    if kind.is_symlink() {
        if !copy_kind.is_symlink() || fs::read_link(src).ok() != fs::read_link(dst).ok() {
            return Err(format!("{} isn't the same link", shown()));
        }
    } else if kind.is_dir() {
        if !copy_kind.is_dir() || copy_kind.is_symlink() {
            return Err(format!("{} isn't a folder", shown()));
        }
        let entries = fs::read_dir(src)
            .map_err(|error| format!("{} can't be read: {error}", src.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("{} can't be read: {error}", src.display()))?;
            let name = entry.file_name();
            compare_entry(&src.join(&name), &dst.join(&name), checked)?;
        }
    } else if kind.is_file() {
        if !copy_kind.is_file() || copy_kind.is_symlink() {
            return Err(format!("{} isn't a file", shown()));
        }
        if source.len() != copy.len() {
            return Err(format!(
                "{} has {} bytes, the original {}",
                shown(),
                copy.len(),
                source.len()
            ));
        }
        // A copy carries the original's time (`durable`). Another time means
        // one of the two was written to since, or a filesystem that keeps no
        // times: only the contents can tell.
        if !durable::same_time(&source, &copy)
            && !durable::same_content(src, dst)
                .map_err(|error| format!("{} can't be compared: {error}", shown()))?
        {
            return Err(format!(
                "{} no longer holds the same as the original",
                shown()
            ));
        }
    } else if source.mode() & 0o170_000 != copy.mode() & 0o170_000 {
        return Err(format!("{} isn't the same kind of file", shown()));
    }
    checked.push(Checked::new(src, &source));
    Ok(())
}

/// How many entries that stayed are named.
const NAMED: usize = 3;

/// Remove the entries `compare` found, and nothing else: a file only while
/// it's still the one that was compared, a folder only once it's empty. What
/// was already gone is fine. The error says what stayed, and why.
fn remove_checked(checked: &[Checked]) -> Result<(), String> {
    let mut kept: Vec<String> = Vec::new();
    // Files with several names here: removing one name changes the others'
    // `ctime`, which then no longer tells an edit.
    let mut unlinked: HashSet<(u64, u64)> = HashSet::new();
    for entry in checked {
        let now = match fs::symlink_metadata(&entry.path) {
            Ok(now) => now,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                kept.push(format!("{}: {error}", entry.path.display()));
                continue;
            }
        };
        let removed = if entry.is_folder && now.is_dir() {
            match fs::remove_dir(&entry.path) {
                Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => {
                    kept.extend(new_entries(entry, checked));
                    if kept.is_empty() {
                        kept.push(format!("{} isn't empty", entry.path.display()));
                    }
                    continue;
                }
                other => other,
            }
        } else {
            let mut stamp = SourceStamp::of(&now);
            if unlinked.contains(&entry.id) {
                stamp.ctime = entry.stamp.ctime;
            }
            if (now.dev(), now.ino()) != entry.id || stamp != entry.stamp {
                kept.push(format!(
                    "{} changed after it was copied, so it was kept",
                    entry.path.display()
                ));
                continue;
            }
            if now.nlink() > 1 {
                unlinked.insert(entry.id);
            }
            fs::remove_file(&entry.path)
        };
        if let Err(error) = removed {
            kept.push(format!("{}: {error}", entry.path.display()));
        }
    }
    if kept.is_empty() {
        return Ok(());
    }
    let more = kept.len().saturating_sub(NAMED);
    kept.truncate(NAMED);
    let mut why = kept.join("; ");
    if more > 0 {
        why.push_str(&format!(" (and {more} more)"));
    }
    Err(why)
}

/// What is in a compared folder that wasn't when it was compared, in words.
/// Empty when only entries that stayed for their own reason are left in it.
fn new_entries(folder: &Checked, checked: &[Checked]) -> Vec<String> {
    let known: HashSet<&Path> = checked
        .iter()
        .filter(|entry| entry.path.parent() == Some(&folder.path))
        .map(|entry| entry.path.as_path())
        .collect();
    fs::read_dir(&folder.path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| !known.contains(path.as_path()))
                .map(|path| {
                    format!(
                        "{} was saved after the rest was copied, so it was kept",
                        path.display()
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Remove a copy Gimbal made itself. It has its original's permissions, so a
/// read-only folder in it is opened first.
pub(super) fn remove_copy(path: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        let _ = access::add_owner_bits(path);
    }
    remove_tree(path)
}

/// Remove a file, a symlink (never what it points to) or a folder tree.
pub(super) fn remove_tree(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gimbal-p2bm-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_route_copies_only_the_users_items_on_another_filesystem() {
        let (one, two) = (Some(1), Some(2));
        // Home folder, trash and item on one filesystem: GIO's rename.
        assert_eq!(route_for(Scope::User, one, one, one, false), Route::Gio);
        // Another drive.
        assert_eq!(route_for(Scope::User, two, one, one, false), Route::Home);
        // ~/.cache on Gimbal OS: its own subvolume, the trash isn't.
        assert_eq!(route_for(Scope::User, two, one, two, false), Route::Home);
        // A trash on another filesystem than the home folder.
        assert_eq!(route_for(Scope::User, one, one, two, false), Route::Home);
        assert_eq!(route_for(Scope::Admin, two, one, one, false), Route::Gio);
        assert_eq!(route_for(Scope::User, two, one, one, true), Route::Gio);
        assert_eq!(route_for(Scope::User, None, one, one, false), Route::Gio);
    }

    #[test]
    fn trash_names_count_up() {
        let name = std::ffi::OsStr::new("report.pdf");
        assert_eq!(candidate_name(name, 1), "report.pdf");
        assert_eq!(candidate_name(name, 2), "report.pdf.2");
        assert_eq!(candidate_name(name, 3), "report.pdf.3");
    }

    #[test]
    fn a_checked_removal_removes_only_an_identical_copy() {
        let dir = scratch("checked");
        let make = |root: &Path| {
            fs::create_dir_all(root.join("sub")).unwrap();
            fs::write(root.join("a.txt"), b"hello").unwrap();
            fs::write(root.join("sub/b.bin"), vec![7u8; 4096]).unwrap();
            symlink("a.txt", root.join("link")).unwrap();
        };
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        make(&src);
        make(&dst);
        assert_eq!(remove_after_copy(&src, &dst), Ok(()));
        assert!(!src.exists() && dst.join("sub/b.bin").is_file());

        // A size mismatch, a missing entry, a kind change and a link change
        // each remove nothing.
        type Spoil = fn(&Path);
        let spoils: [(Spoil, &str); 4] = [
            (|d| fs::write(d.join("a.txt"), b"hell").unwrap(), "bytes"),
            (|d| fs::remove_file(d.join("sub/b.bin")).unwrap(), "missing"),
            (
                |d| {
                    fs::remove_file(d.join("a.txt")).unwrap();
                    fs::create_dir(d.join("a.txt")).unwrap();
                },
                "isn't a file",
            ),
            (
                |d| {
                    fs::remove_file(d.join("link")).unwrap();
                    symlink("sub", d.join("link")).unwrap();
                },
                "same link",
            ),
        ];
        for (spoil, word) in spoils {
            let (src, dst) = (dir.join("src2"), dir.join("dst2"));
            let _ = fs::remove_dir_all(&src);
            let _ = fs::remove_dir_all(&dst);
            make(&src);
            make(&dst);
            spoil(&dst);
            match remove_after_copy(&src, &dst) {
                Err(Removal::Mismatch(why)) => assert!(why.contains(word), "{word}: {why}"),
                other => panic!("{word}: {other:?}"),
            }
            assert!(src.join("sub/b.bin").is_file(), "{word}: the source stays");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Another program works in the folder between the check and the removal.
    #[test]
    fn a_removal_leaves_whatever_the_check_didnt_see() {
        let dir = scratch("saved-meanwhile");
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        for root in [&src, &dst] {
            fs::create_dir_all(root.join("sub/deep")).unwrap();
            for name in ["a.txt", "edited.txt", "sub/b.txt", "sub/deep/c.txt"] {
                fs::write(root.join(name), b"same").unwrap();
            }
        }
        // Two names of one file, both of which must go.
        fs::hard_link(src.join("a.txt"), src.join("sub/a-again.txt")).unwrap();
        fs::write(dst.join("sub/a-again.txt"), b"same").unwrap();

        let checked = compare(&src, &dst).unwrap();
        fs::write(src.join("sub/deep/thesis.txt"), b"an hour of work").unwrap();
        fs::write(src.join("edited.txt"), b"mine").unwrap();
        let why = remove_checked(&checked).unwrap_err();
        assert!(why.contains("sub/deep/thesis.txt was saved after"), "{why}");
        assert!(why.contains("edited.txt changed after"), "{why}");
        assert!(!why.contains("more"), "each named once: {why}");

        assert_eq!(
            fs::read(src.join("sub/deep/thesis.txt")).unwrap(),
            b"an hour of work"
        );
        assert_eq!(fs::read(src.join("edited.txt")).unwrap(), b"mine");
        for gone in ["a.txt", "sub/a-again.txt", "sub/b.txt", "sub/deep/c.txt"] {
            assert!(!src.join(gone).exists(), "{gone}");
        }

        // A file swapped for another with the same size and time stays.
        fs::remove_dir_all(&src).unwrap();
        fs::remove_dir_all(&dst).unwrap();
        for root in [&src, &dst] {
            fs::create_dir(root).unwrap();
            fs::write(root.join("a.txt"), b"same").unwrap();
        }
        let checked = compare(&src, &dst).unwrap();
        let time = fs::metadata(src.join("a.txt")).unwrap().modified().unwrap();
        fs::write(dir.join("other"), b"mine").unwrap();
        fs::File::options()
            .write(true)
            .open(dir.join("other"))
            .unwrap()
            .set_modified(time)
            .unwrap();
        fs::rename(dir.join("other"), src.join("a.txt")).unwrap();
        assert!(remove_checked(&checked).is_err());
        assert_eq!(fs::read(src.join("a.txt")).unwrap(), b"mine");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_is_removed_never_its_target() {
        let dir = scratch("link");
        fs::create_dir(dir.join("target")).unwrap();
        fs::write(dir.join("target/keep.txt"), b"keep").unwrap();
        symlink(dir.join("target"), dir.join("link")).unwrap();
        remove_tree(&dir.join("link")).unwrap();
        assert!(dir.join("target/keep.txt").is_file());
        fs::remove_dir_all(&dir).unwrap();
    }
}
