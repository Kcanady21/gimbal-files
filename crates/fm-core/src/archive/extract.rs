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
use super::{ArchiveError, ArchiveIndex, ArchiveLimits, Entry, EntryKind, Progress, quoted};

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
    mut policy: ConflictPolicy<'_>,
    limits: &ArchiveLimits,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractReport, ArchiveError> {
    let index = super::list(path, limits, cancel)?;
    let wanted = select(&index, entries)?;

    fs::create_dir_all(target_dir).map_err(|error| {
        ArchiveError::io(format!("create {}", quoted(target_dir.as_os_str())), error)
    })?;

    let total_bytes = wanted
        .iter()
        .map(|&position| index.entries[position].size)
        .fold(0u64, u64::saturating_add);
    let mut reporter = Reporter::new(wanted.len(), Some(total_bytes), progress);
    let mut budget = Budget::new(limits, source::file_len(path)?);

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
        let entry = &index.entries[position];
        reporter.current(&entry.path);
        let outcome = match classify(entry) {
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
        let by_ordinal: HashMap<u32, usize> = pending
            .iter()
            .enumerate()
            .map(|(position, file)| (file.entry.ordinal, position))
            .collect();
        let want = Want::many(by_ordinal.keys().copied());
        let mut sink_error: Option<ArchiveError> = None;

        let result = source::format_for(index.kind()).for_each(
            source::reopen(path)?,
            &want,
            cancel,
            &mut |ordinal, reader| {
                let Some(&position) = by_ordinal.get(&ordinal) else {
                    return Ok(());
                };
                let file = &pending[position];
                match write_file(file, reader, cancel, &mut budget, &mut reporter) {
                    Ok(target) => {
                        report.items.push(ItemOutcome {
                            entry: file.entry.path.clone(),
                            outcome: Outcome::Extracted(target),
                        });
                        reporter.entry_done();
                        Ok(())
                    }
                    Err(error) => {
                        sink_error = Some(error);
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
fn classify(entry: &Entry) -> Option<Outcome> {
    if entry.unsafe_path {
        return Some(Outcome::Refused(ArchiveError::UnsafeEntry {
            entry: entry.path.clone(),
        }));
    }
    if entry.encrypted {
        return Some(Outcome::Refused(ArchiveError::Encrypted {
            entry: entry.path.clone(),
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

    // A rename replaces whatever is at the target; a hard link refuses to.
    // The policy already decided which of those this entry is allowed.
    let placed = if file.replace {
        fs::rename(&temp_path, &file.target)
    } else {
        fs::hard_link(&temp_path, &file.target).and_then(|()| fs::remove_file(&temp_path))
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
