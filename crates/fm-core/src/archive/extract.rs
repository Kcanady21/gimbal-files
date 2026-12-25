// SPDX-License-Identifier: GPL-3.0-or-later
//! Writing chosen archive entries into a folder, without ever leaving it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use super::limit::Budget;
use super::path::{self, NameRules, Placement};
use super::source::{self, Pump, Reporter, Want};
use super::{ArchiveError, ArchiveIndex, Entry, EntryKind, Progress, ReadOptions, quoted};
use crate::fsutil::{hard_link, place};

/// What to do when a file already exists where an entry would go.
pub enum ConflictPolicy<'a> {
    /// Keep the file that is already there.
    Skip,
    /// Replace it with the archive's entry.
    Replace,
    /// Keep both, naming the new one `name (copy).ext`.
    KeepBoth,
    /// Ask the caller, through a callback that receives the entry and the
    /// path it would write.
    Ask(&'a mut dyn FnMut(&Entry, &Path) -> ConflictChoice),
}

/// What an [`ConflictPolicy::Ask`] callback decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    Skip,
    Replace,
    KeepBoth,
    Cancel,
}

/// Why an entry was listed but not written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// A file with that name is already in the target folder.
    AlreadyExists,
    /// A symbolic link: it is listed, never created.
    Symlink,
    /// A device, FIFO or hard link: it is listed, never created.
    SpecialFile,
}

/// What happened to one entry.
#[derive(Debug)]
pub enum Outcome {
    Extracted(PathBuf),
    Skipped(SkipReason),
    Refused(ArchiveError),
}

/// One line of an extraction's result.
#[derive(Debug)]
pub struct ItemOutcome {
    pub entry: OsString,
    pub outcome: Outcome,
}

/// What [`extract`] did.
#[derive(Debug)]
pub struct ExtractReport {
    pub items: Vec<ItemOutcome>,
}

impl ExtractReport {
    pub fn extracted(&self) -> usize {
        self.items
            .iter()
            .filter(|item| matches!(item.outcome, Outcome::Extracted(_)))
            .count()
    }

    pub fn refused(&self) -> usize {
        self.items
            .iter()
            .filter(|item| matches!(item.outcome, Outcome::Refused(_)))
            .count()
    }
}

/// A file entry that survived the index checks and still needs its data.
struct PendingFile {
    entry: Entry,
    target: PathBuf,
    replace: bool,
}

enum Prepared {
    Skip(SkipReason),
    Write { target: PathBuf, replace: bool },
}

/// Writes the entries named by `entries`, or everything under a named folder,
/// into `target_dir`.
pub fn extract(
    path: &Path,
    entries: &[OsString],
    target_dir: &Path,
    policy: ConflictPolicy<'_>,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractReport, ArchiveError> {
    let index = super::list(path, options, cancel)?;
    extract_from_index(
        path, &index, entries, target_dir, policy, options, cancel, progress,
    )
}

/// [`extract`] with an index the caller already read from `path`, so a
/// planner that listed the archive doesn't make the job list it again (a
/// tar.xz has no table of contents: listing it decodes the whole stream).
/// The caller must know the file hasn't changed since; fileops checks its
/// size and modification time.
#[allow(clippy::too_many_arguments)]
pub fn extract_from_index(
    path: &Path,
    index: &ArchiveIndex,
    entries: &[OsString],
    target_dir: &Path,
    policy: ConflictPolicy<'_>,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractReport, ArchiveError> {
    let wanted = select(index, entries)?;
    extract_indexed(
        path,
        index.kind(),
        &index.entries,
        wanted,
        target_dir,
        policy,
        options,
        cancel,
        progress,
    )
}

/// Writes one entry (and, for a folder, everything under it) so that it lands
/// at exactly `dest`, keeping its own name and dropping the folders above it.
///
/// [`extract`] preserves an entry's whole archive path, which is right for a
/// whole archive and wrong for copying one row out of a subfolder: a copy of
/// `docs/report.txt` belongs at `to/report.txt`, not `to/docs/report.txt`.
/// Everything else, including every safety check, is the same work.
pub fn extract_one(
    path: &Path,
    entry: impl AsRef<Path>,
    dest: &Path,
    policy: ConflictPolicy<'_>,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractReport, ArchiveError> {
    let index = super::list(path, options, cancel)?;
    extract_one_from_index(path, &index, entry, dest, policy, options, cancel, progress)
}

/// [`extract_one`] with an index the caller already read; see
/// [`extract_from_index`].
#[allow(clippy::too_many_arguments)]
pub fn extract_one_from_index(
    path: &Path,
    index: &ArchiveIndex,
    entry: impl AsRef<Path>,
    dest: &Path,
    policy: ConflictPolicy<'_>,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractReport, ArchiveError> {
    let wanted_entry = entry.as_ref();
    let root = index
        .entry(wanted_entry)
        .ok_or_else(|| ArchiveError::NotFound {
            entry: wanted_entry.as_os_str().to_os_string(),
        })?;
    let Some(dest_name) = dest.file_name() else {
        return Err(ArchiveError::io(
            format!("use {} as an extraction target", quoted(dest.as_os_str())),
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "it has no file name"),
        ));
    };

    let root_position = index
        .entries
        .iter()
        .position(|candidate| std::ptr::eq(candidate, root))
        .expect("the entry comes from this index");
    let mut positions = vec![root_position];
    if root.kind == EntryKind::Folder && !root.unsafe_path {
        let mut prefix = root.path.clone();
        prefix.push("/");
        let prefix = prefix.as_os_str().as_encoded_bytes();
        for (position, candidate) in index.entries.iter().enumerate() {
            if candidate
                .path
                .as_os_str()
                .as_encoded_bytes()
                .starts_with(prefix)
            {
                positions.push(position);
            }
        }
    }
    positions.sort_unstable();

    let base = Path::new(&root.path);
    let mut prepared = Vec::with_capacity(positions.len());
    let mut wanted = Vec::with_capacity(positions.len());
    for position in positions {
        let mut cloned = index.entries[position].clone();
        let relative = Path::new(&cloned.path)
            .strip_prefix(base)
            .unwrap_or_else(|_| Path::new(""));
        let mut path = dest_name.to_os_string();
        if !relative.as_os_str().is_empty() {
            path.push("/");
            path.push(relative.as_os_str());
        }
        cloned.path = path;
        wanted.push(prepared.len());
        prepared.push(cloned);
    }

    let target_dir = dest.parent().unwrap_or_else(|| Path::new("/"));
    extract_indexed(
        path,
        index.kind(),
        &prepared,
        wanted,
        target_dir,
        policy,
        options,
        cancel,
        progress,
    )
}

/// The shared body of [`extract`] and [`extract_one`]; the two public
/// entry points are the only callers.
#[allow(clippy::too_many_arguments)]
fn extract_indexed(
    path: &Path,
    kind: super::ArchiveKind,
    entries: &[Entry],
    wanted: Vec<usize>,
    target_dir: &Path,
    mut policy: ConflictPolicy<'_>,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractReport, ArchiveError> {
    fs::create_dir_all(target_dir).map_err(|error| {
        ArchiveError::io(format!("create {}", quoted(target_dir.as_os_str())), error)
    })?;

    // A file with several names has its data once.
    let mut counted = HashSet::new();
    let total_bytes = wanted
        .iter()
        .map(|&position| &entries[position])
        .filter(|entry| entry.kind != EntryKind::File || counted.insert(entry.ordinal))
        .map(|entry| entry.size)
        .fold(0u64, u64::saturating_add);
    let mut reporter = Reporter::new(wanted.len(), Some(total_bytes), progress);
    let mut budget = Budget::new(&options.limits, source::file_len(path)?);

    let mut report = ExtractReport { items: Vec::new() };
    let mut checked: HashSet<PathBuf> = HashSet::new();
    let mut folder_times: Vec<(PathBuf, SystemTime)> = Vec::new();
    let mut pending: Vec<PendingFile> = Vec::new();
    let mut reserved: HashSet<PathBuf> = HashSet::new();

    // Everything that needs no file data first: folders, links and refusals.
    for &position in &wanted {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        let entry = &entries[position];
        reporter.current(&entry.path);
        let outcome = match classify(entry, path, options) {
            Some(outcome) => outcome,
            None if entry.kind == EntryKind::Folder => {
                match extract_folder(entry, target_dir, &mut checked, &mut folder_times) {
                    Ok(outcome) => outcome,
                    Err(error) => refused_or(error)?,
                }
            }
            None => match prepare_file(entry, target_dir, &mut checked, &mut policy, &mut reserved)
            {
                Ok(Prepared::Skip(reason)) => Outcome::Skipped(reason),
                Ok(Prepared::Write { target, replace }) => {
                    pending.push(PendingFile {
                        entry: entry.clone(),
                        target,
                        replace,
                    });
                    continue;
                }
                Err(error) => refused_or(error)?,
            },
        };
        report.items.push(ItemOutcome {
            entry: entry.path.clone(),
            outcome,
        });
        reporter.entry_done();
    }

    // One pass through the archive for the files that are left.
    if !pending.is_empty() {
        // The names of one file (hard links in a tar) share its data.
        let mut by_ordinal: HashMap<u32, Vec<usize>> = HashMap::new();
        for (position, file) in pending.iter().enumerate() {
            by_ordinal
                .entry(file.entry.ordinal)
                .or_default()
                .push(position);
        }
        let want = Want::many(by_ordinal.keys().copied());
        let mut sink_error: Option<ArchiveError> = None;

        let result = source::format_for(kind).for_each(
            path,
            source::reopen(path)?,
            &want,
            options,
            cancel,
            &mut |ordinal, reader| {
                let Some((&position, names)) = by_ordinal
                    .get(&ordinal)
                    .and_then(|positions| positions.split_first())
                else {
                    return Ok(());
                };
                let file = &pending[position];
                let mut landed = |file: &PendingFile, target: PathBuf| {
                    report.items.push(ItemOutcome {
                        entry: file.entry.path.clone(),
                        outcome: Outcome::Extracted(target),
                    });
                };
                let written = write_file(file, reader, cancel, &mut budget, &mut reporter)
                    .and_then(|first| {
                        reporter.entry_done();
                        for &position in names {
                            let name = &pending[position];
                            link_file(name, &first, cancel, &mut budget, &mut reporter)?;
                            landed(name, name.target.clone());
                            reporter.entry_done();
                        }
                        landed(file, first);
                        Ok(())
                    });
                match written {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        // A ZipCrypto or 7z wrong password can pass its weak
                        // verifier and only fail at the CRC. The sink stops
                        // the backend with Cancelled, so the precise error is
                        // mapped here.
                        sink_error = Some(
                            if file.entry.encrypted
                                && options.has_password()
                                && matches!(error, ArchiveError::Damaged { .. })
                            {
                                ArchiveError::WrongPassword {
                                    maybe_damaged: true,
                                }
                            } else {
                                error
                            },
                        );
                        Err(ArchiveError::Cancelled)
                    }
                }
            },
        );

        if let Err(error) = result {
            // A sink failure is more precise than the cancellation the
            // backend reports on the way out.
            return Err(sink_error.take().unwrap_or(error));
        }
        if let Some(error) = sink_error.take() {
            return Err(error);
        }
    }

    set_folder_times(folder_times);
    reporter.finish();
    report
        .items
        .sort_by(|left, right| left.entry.cmp(&right.entry));
    Ok(report)
}

/// Why an entry is refused or skipped without touching the filesystem.
fn classify(entry: &Entry, path: &Path, options: &ReadOptions<'_>) -> Option<Outcome> {
    if entry.unsafe_path {
        return Some(Outcome::Refused(ArchiveError::UnsafeEntry {
            entry: entry.path.clone(),
        }));
    }
    if entry.encrypted && !options.has_password() {
        return Some(Outcome::Refused(ArchiveError::PasswordNeeded {
            archive: path.to_path_buf(),
        }));
    }
    if let Some(method) = &entry.unsupported {
        return Some(Outcome::Refused(ArchiveError::UnsupportedEntry {
            entry: entry.path.clone(),
            method: method.clone(),
        }));
    }
    match entry.kind {
        EntryKind::Symlink => Some(Outcome::Skipped(SkipReason::Symlink)),
        EntryKind::Other => Some(Outcome::Skipped(SkipReason::SpecialFile)),
        EntryKind::Folder | EntryKind::File => None,
    }
}

/// An unsafe path found on disk refuses this entry alone; anything else stops
/// the run.
fn refused_or(error: ArchiveError) -> Result<Outcome, ArchiveError> {
    if matches!(error, ArchiveError::UnsafeEntry { .. }) {
        Ok(Outcome::Refused(error))
    } else {
        Err(error)
    }
}

fn extract_folder(
    entry: &Entry,
    target_dir: &Path,
    checked: &mut HashSet<PathBuf>,
    folder_times: &mut Vec<(PathBuf, SystemTime)>,
) -> Result<Outcome, ArchiveError> {
    let target = checked_target(target_dir, Path::new(&entry.path), checked)?;
    if let Ok(metadata) = fs::symlink_metadata(&target)
        && !metadata.is_dir()
    {
        return Ok(Outcome::Skipped(SkipReason::AlreadyExists));
    }
    match fs::create_dir_all(&target) {
        Ok(()) => {
            if let Some(time) = entry.modified {
                folder_times.push((target.clone(), time));
            }
            Ok(Outcome::Extracted(target))
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Outcome::Skipped(SkipReason::AlreadyExists))
        }
        Err(error) => Err(ArchiveError::io(
            format!("create the folder {}", quoted(&entry.path)),
            error,
        )),
    }
}

fn prepare_file(
    entry: &Entry,
    target_dir: &Path,
    checked: &mut HashSet<PathBuf>,
    policy: &mut ConflictPolicy<'_>,
    reserved: &mut HashSet<PathBuf>,
) -> Result<Prepared, ArchiveError> {
    let original = checked_target(target_dir, Path::new(&entry.path), checked)?;
    let Ok(metadata) = fs::symlink_metadata(&original) else {
        reserved.insert(original.clone());
        return Ok(Prepared::Write {
            target: original,
            replace: false,
        });
    };

    match choose(policy, entry, &original) {
        ConflictChoice::Cancel => Err(ArchiveError::Cancelled),
        ConflictChoice::Skip => Ok(Prepared::Skip(SkipReason::AlreadyExists)),
        ConflictChoice::Replace if metadata.is_dir() => {
            Ok(Prepared::Skip(SkipReason::AlreadyExists))
        }
        ConflictChoice::Replace => Ok(Prepared::Write {
            target: original,
            replace: true,
        }),
        ConflictChoice::KeepBoth => {
            let target = free_copy_name(&original, reserved);
            reserved.insert(target.clone());
            Ok(Prepared::Write {
                target,
                replace: false,
            })
        }
    }
}

fn choose(policy: &mut ConflictPolicy<'_>, entry: &Entry, target: &Path) -> ConflictChoice {
    match policy {
        ConflictPolicy::Skip => ConflictChoice::Skip,
        ConflictPolicy::Replace => ConflictChoice::Replace,
        ConflictPolicy::KeepBoth => ConflictChoice::KeepBoth,
        ConflictPolicy::Ask(callback) => callback(entry, target),
    }
}

/// Every path component below `target_dir` is checked for a symbolic link
/// before anything is created, so a link already on disk cannot send a write
/// elsewhere. Components already checked are cached.
fn checked_target(
    target_dir: &Path,
    inner: &Path,
    checked: &mut HashSet<PathBuf>,
) -> Result<PathBuf, ArchiveError> {
    let mut result = target_dir.to_path_buf();
    for component in inner.components() {
        let Component::Normal(part) = component else {
            return Err(ArchiveError::UnsafeEntry {
                entry: inner.as_os_str().to_os_string(),
            });
        };
        result.push(part);
    }

    let mut current = target_dir.to_path_buf();
    for component in inner.components() {
        let Component::Normal(part) = component else {
            unreachable!("the first pass refused every other component");
        };
        current.push(part);
        if checked.contains(&current) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ArchiveError::UnsafeEntry {
                    entry: inner.as_os_str().to_os_string(),
                });
            }
            Ok(_) => {
                checked.insert(current.clone());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                checked.insert(current.clone());
            }
            // Permission errors and the like are left for the operation
            // itself, which produces a precise message.
            Err(_) => {}
        }
    }
    Ok(result)
}

/// Give the extracted file `first` another name, as the archive has it: a hard
/// link, or on a drive that has none (FAT, exFAT) a copy.
fn link_file(
    file: &PendingFile,
    first: &Path,
    cancel: &dyn Fn() -> bool,
    budget: &mut Budget,
    reporter: &mut Reporter<'_>,
) -> Result<(), ArchiveError> {
    let parent = file.target.parent().unwrap_or_else(|| Path::new("."));
    let linked = fs::create_dir_all(parent).and_then(|()| {
        match file.replace {
            // Only a rename replaces, once the new file is whole.
            true => Err(std::io::ErrorKind::Unsupported.into()),
            false => hard_link(first, &file.target),
        }
    });
    match linked {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(ArchiveError::io(
            format!("write {}", quoted(file.target.as_os_str())),
            error,
        )),
        Err(_) => {
            let mut contents = File::open(first).map_err(|error| {
                ArchiveError::io(format!("read {}", quoted(first.as_os_str())), error)
            })?;
            write_file(file, &mut contents, cancel, budget, reporter).map(|_| ())
        }
    }
}

fn write_file(
    file: &PendingFile,
    reader: &mut dyn Read,
    cancel: &dyn Fn() -> bool,
    budget: &mut Budget,
    reporter: &mut Reporter<'_>,
) -> Result<PathBuf, ArchiveError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    budget.check_entry(&file.entry)?;
    budget.admit(file.entry.size)?;

    let parent = file
        .target
        .parent()
        .ok_or_else(|| ArchiveError::damaged("an entry's target has no folder"))?;
    fs::create_dir_all(parent).map_err(|error| {
        ArchiveError::io(
            format!("create the folder {}", quoted(parent.as_os_str())),
            error,
        )
    })?;

    let name = file
        .target
        .file_name()
        .unwrap_or_else(|| OsStr::new("entry"));
    let (temp_path, mut output) = loop {
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{}.gimbal-extract-{}-{sequence}",
            name.to_string_lossy(),
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(ArchiveError::io(
                    format!("create {}", quoted(candidate.as_os_str())),
                    error,
                ));
            }
        }
    };

    let result = (|| -> Result<(), ArchiveError> {
        {
            let base = reporter.bytes_done();
            let mut report = |bytes: u64| reporter.set_bytes(base + bytes);
            let mut pump = Pump::new(cancel, budget, Some(&mut report));
            pump.transfer(reader, Some(&mut output), &file.entry)?;
            pump.finish();
        }

        // `create_new` applies the umask to 0o666; recover the mask and apply
        // it to the mode the archive asks for.
        let created = output
            .metadata()
            .map_err(|error| ArchiveError::io("read the new file's mode", error))?
            .permissions()
            .mode()
            & 0o777;
        let umask = 0o666 & !created;
        let executable = file.entry.unix_mode.unwrap_or(0o644) & 0o111;
        let mode = (0o644 | executable) & !umask & 0o777;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(mode))
            .map_err(|error| ArchiveError::io("set the new file's permissions", error))?;

        if let Some(modified) = file.entry.modified {
            output
                .set_modified(modified)
                .map_err(|error| ArchiveError::io("set the new file's time", error))?;
        }
        Ok(())
    })();

    if let Err(error) = result {
        drop(output);
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    drop(output);

    // A rename replaces whatever is at the target; placing refuses to.
    // The policy already decided which of those this entry is allowed.
    let placed = if file.replace {
        fs::rename(&temp_path, &file.target)
    } else {
        place(&temp_path, &file.target)
    };
    if let Err(error) = placed {
        let _ = fs::remove_file(&temp_path);
        return Err(ArchiveError::io(
            format!("write {}", quoted(file.target.as_os_str())),
            error,
        ));
    }

    Ok(file.target.clone())
}

/// The `KeepBoth` name: `name (copy).ext`, then `name (copy 2).ext`.
fn copy_name(name: &OsStr, number: usize) -> OsString {
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or(name);
    let suffix = if number == 0 {
        " (copy)".to_string()
    } else {
        format!(" (copy {})", number + 1)
    };
    let mut result = stem.to_os_string();
    result.push(suffix);
    if let Some(extension) = path.extension() {
        result.push(".");
        result.push(extension);
    }
    result
}

fn free_copy_name(target: &Path, reserved: &HashSet<PathBuf>) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target.file_name().unwrap_or_else(|| OsStr::new("entry"));
    for number in 0..10_000 {
        let candidate = parent.join(copy_name(name, number));
        if fs::symlink_metadata(&candidate).is_err() && !reserved.contains(&candidate) {
            return candidate;
        }
    }
    parent.join(copy_name(name, 9_999))
}

fn set_folder_times(mut times: Vec<(PathBuf, SystemTime)>) {
    times.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, time) in times {
        if let Ok(folder) = File::open(&path) {
            let _ = folder.set_modified(time);
        }
    }
}

fn select(index: &ArchiveIndex, names: &[OsString]) -> Result<Vec<usize>, ArchiveError> {
    if names.is_empty() {
        return Ok((0..index.entries.len()).collect());
    }

    let mut chosen = BTreeSet::new();
    for name in names {
        if name.is_empty() {
            return Ok((0..index.entries.len()).collect());
        }

        let mut position = index.by_path.get(name).copied();
        if position.is_none()
            && let Placement::Safe(path) = path::place(name.as_bytes(), NameRules::SlashOnly)
        {
            position = index.by_path.get(&path).copied();
        }
        let Some(start) = position else {
            return Err(ArchiveError::NotFound {
                entry: name.clone(),
            });
        };
        chosen.insert(start);

        let entry = &index.entries[start];
        if entry.kind == EntryKind::Folder && !entry.unsafe_path {
            let mut prefix = entry.path.clone();
            prefix.push("/");
            let prefix = prefix.as_os_str().as_encoded_bytes();
            for (candidate, other) in index.entries.iter().enumerate() {
                if other
                    .path
                    .as_os_str()
                    .as_encoded_bytes()
                    .starts_with(prefix)
                {
                    chosen.insert(candidate);
                }
            }
        }
    }
    Ok(chosen.into_iter().collect())
}
