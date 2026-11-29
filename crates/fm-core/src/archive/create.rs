// SPDX-License-Identifier: GPL-3.0-or-later
//! Packing a selection into a new archive.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::source::Reporter;
use super::{ArchiveError, ArchiveKind, Progress, quoted};

/// How hard to compress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionLevel {
    Fast,
    #[default]
    Default,
    Best,
}

/// Options for [`create`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CreateOptions {
    pub level: CompressionLevel,
}

/// One source that was left out, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedSource {
    pub path: PathBuf,
    pub reason: String,
}

/// What [`create`] wrote.
#[derive(Debug)]
pub struct CreateReport {
    pub path: PathBuf,
    pub entries: usize,
    pub bytes: u64,
    pub skipped: Vec<SkippedSource>,
}

/// One file, folder or link to put in the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ItemKind {
    File,
    Folder,
    Symlink,
}

#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub(crate) path: PathBuf,
    pub(crate) rel: OsString,
    pub(crate) kind: ItemKind,
    pub(crate) size: u64,
    pub(crate) mode: u32,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) link_target: Option<OsString>,
}

impl Item {
    /// The name inside the archive, as bytes. `/`-separated.
    pub(crate) fn name_bytes(&self) -> Vec<u8> {
        self.rel.as_bytes().to_vec()
    }

    /// The same name with a trailing `/`, which is how zip marks a folder.
    pub(crate) fn directory_name_bytes(&self) -> Vec<u8> {
        let mut name = self.name_bytes();
        if !name.ends_with(b"/") {
            name.push(b'/');
        }
        name
    }
}

/// Writes `sources` (files and folders under `base_dir`) into a new archive
/// at `dest`.
///
/// The archive is written to a temp file in `dest`'s folder and hard-linked
/// into place, so a cancelled or failed run leaves no partial archive and an
/// existing `dest` is never overwritten.
pub fn create(
    kind: ArchiveKind,
    sources: &[PathBuf],
    base_dir: &Path,
    dest: &Path,
    options: CreateOptions,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<CreateReport, ArchiveError> {
    if !kind.can_create() {
        return Err(ArchiveError::CannotCreate { kind: kind.label() });
    }

    let base = fs::canonicalize(base_dir)
        .map_err(|error| ArchiveError::io("find the folder being archived", error))?;
    let (items, skipped) = collect(sources, &base, kind, cancel)?;
    let total_bytes = items
        .iter()
        .filter(|item| item.kind == ItemKind::File)
        .fold(0u64, |total, item| total.saturating_add(item.size));

    if fs::symlink_metadata(dest).is_ok() {
        return Err(ArchiveError::AlreadyExists {
            path: dest.to_path_buf(),
        });
    }

    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let name = dest
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("Archive"));
    let (temp_path, file) = create_temp(parent, name)?;

    let mut reporter = Reporter::new(items.len(), Some(total_bytes), progress);
    let written = match kind {
        ArchiveKind::Zip => super::zipfmt::write(file, &items, &options, cancel, &mut reporter),
        ArchiveKind::SevenZ => {
            super::sevenzfmt::write(file, &items, &options, cancel, &mut reporter)
        }
        ArchiveKind::TarGz | ArchiveKind::TarXz => {
            super::tarfmt::write(file, kind, &items, &options, cancel, &mut reporter)
        }
        other => Err(ArchiveError::CannotCreate {
            kind: other.label(),
        }),
    };

    if let Err(error) = written {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    reporter.finish();

    // Linking refuses to replace an existing name, which `dest` must not be.
    if let Err(error) = fs::hard_link(&temp_path, dest) {
        let _ = fs::remove_file(&temp_path);
        return Err(if error.kind() == io::ErrorKind::AlreadyExists {
            ArchiveError::AlreadyExists {
                path: dest.to_path_buf(),
            }
        } else {
            ArchiveError::io(format!("create {}", quoted(dest.as_os_str())), error)
        });
    }
    let _ = fs::remove_file(&temp_path);

    Ok(CreateReport {
        path: dest.to_path_buf(),
        entries: items.len(),
        bytes: total_bytes,
        skipped,
    })
}

/// The first free archive name in `dir`: `Archive.zip`, `Archive (2).zip`, …
/// A dangling symlink counts as taken.
pub fn free_archive_name(dir: &Path, stem: &str, kind: ArchiveKind) -> PathBuf {
    let extension = kind.extension();
    let mut candidate = dir.join(format!("{stem}.{extension}"));
    let mut number = 2;
    while fs::symlink_metadata(&candidate).is_ok() {
        candidate = dir.join(format!("{stem} ({number}).{extension}"));
        number += 1;
        if number > 10_000 {
            break;
        }
    }
    candidate
}

/// The first free folder name in `dir`: `photos`, `photos (2)`, … A dangling
/// symlink counts as taken, like [`free_archive_name`].
pub fn free_folder_name(dir: &Path, stem: &str) -> PathBuf {
    let mut candidate = dir.join(stem);
    let mut number = 2;
    while fs::symlink_metadata(&candidate).is_ok() {
        candidate = dir.join(format!("{stem} ({number})"));
        number += 1;
        if number > 10_000 {
            break;
        }
    }
    candidate
}

fn create_temp(parent: &Path, name: &std::ffi::OsStr) -> Result<(PathBuf, File), ArchiveError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    loop {
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{}.gimbal-part-{}-{nanos}-{sequence}",
            name.to_string_lossy(),
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(ArchiveError::io(
                    format!("create {}", quoted(candidate.as_os_str())),
                    error,
                ));
            }
        }
    }
}

fn collect(
    sources: &[PathBuf],
    base: &Path,
    kind: ArchiveKind,
    cancel: &dyn Fn() -> bool,
) -> Result<(Vec<Item>, Vec<SkippedSource>), ArchiveError> {
    let base_device = fs::metadata(base)
        .map_err(|error| ArchiveError::io("read the folder being archived", error))?
        .dev();

    let mut stack: Vec<PathBuf> = Vec::new();
    for source in sources {
        stack.push(resolve_source(source, base)?);
    }

    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut items = Vec::new();
    let mut skipped = Vec::new();

    while let Some(path) = stack.pop() {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        if !seen.insert(path.clone()) {
            continue;
        }

        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| ArchiveError::io("read a file being archived", error))?;
        let file_type = metadata.file_type();
        let mode = metadata.permissions().mode() & 0o777;
        let modified = metadata.modified().ok();
        let rel: OsString = path
            .strip_prefix(base)
            .map(|rel| rel.as_os_str().to_os_string())
            .unwrap_or_default();

        if file_type.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|error| ArchiveError::io("read a symbolic link", error))?;
            if rel.is_empty() {
                continue;
            }
            if kind == ArchiveKind::SevenZ {
                skipped.push(SkippedSource {
                    path,
                    reason: "7z archives cannot store symbolic links".to_string(),
                });
                continue;
            }
            items.push(Item {
                path,
                rel: rel.clone(),
                kind: ItemKind::Symlink,
                size: 0,
                mode,
                modified,
                link_target: Some(target.into_os_string()),
            });
            continue;
        }

        if file_type.is_dir() {
            if metadata.dev() != base_device {
                skipped.push(SkippedSource {
                    path,
                    reason: "it is on another filesystem".to_string(),
                });
                continue;
            }
            if !rel.is_empty() {
                items.push(Item {
                    path: path.clone(),
                    rel: rel.clone(),
                    kind: ItemKind::Folder,
                    size: 0,
                    mode,
                    modified,
                    link_target: None,
                });
            }
            let mut children: Vec<PathBuf> = fs::read_dir(&path)
                .map_err(|error| ArchiveError::io("list a folder being archived", error))?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect();
            children.sort_by(|left, right| {
                left.file_name()
                    .unwrap_or_else(|| OsStr::new(""))
                    .as_bytes()
                    .cmp(
                        right
                            .file_name()
                            .unwrap_or_else(|| OsStr::new(""))
                            .as_bytes(),
                    )
            });
            for child in children.into_iter().rev() {
                stack.push(child);
            }
            continue;
        }

        if file_type.is_file() {
            if rel.is_empty() {
                continue;
            }
            items.push(Item {
                path,
                rel: rel.clone(),
                kind: ItemKind::File,
                size: metadata.len(),
                mode,
                modified,
                link_target: None,
            });
            continue;
        }

        skipped.push(SkippedSource {
            path,
            reason: "it is not a regular file, folder or symbolic link".to_string(),
        });
    }

    items.sort_by(|left, right| left.rel.as_bytes().cmp(right.rel.as_bytes()));
    Ok((items, skipped))
}

/// Makes a source absolute under `base` without following the source itself,
/// and refuses one that is not inside `base`.
fn resolve_source(source: &Path, base: &Path) -> Result<PathBuf, ArchiveError> {
    let mut absolute = PathBuf::new();
    for component in base.join(source).components() {
        match component {
            Component::Prefix(prefix) => absolute.push(prefix.as_os_str()),
            Component::RootDir => absolute.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(ArchiveError::NotInsideBase {
                    path: base.join(source),
                });
            }
            Component::Normal(part) => absolute.push(part),
        }
    }

    let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        return Err(ArchiveError::NotInsideBase { path: absolute });
    };
    let parent = fs::canonicalize(parent)
        .map_err(|error| ArchiveError::io("find a file being archived", error))?;
    let path = parent.join(name);
    if !path.starts_with(base) {
        return Err(ArchiveError::NotInsideBase { path });
    }
    Ok(path)
}
