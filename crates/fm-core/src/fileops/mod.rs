// SPDX-License-Identifier: GPL-3.0-or-later
//! File operations: trash, copy, move, rename, new folder, and undo.
//!
//! Nothing here deletes a user's file except (a) Empty Trash and the Trash
//! page's Delete, (b) Delete Permanently, which the UI offers after its own
//! confirmation (an administrator tab, or no room in the Trash, P2bm), and
//! (c) the checked removal after a copy (`home_trash::remove_after_copy`): a
//! move's originals between drives, an item copied into the Trash from
//! another drive, and a trash entry copied back to another drive. Removing
//! anything else goes to the Trash on the main drive (P2bm), and undoing a
//! copy trashes the copies. The module is pure
//! planning plus blocking GIO calls, so a UI can run [`FileOperations::execute`]
//! on a worker thread: it never needs the main loop.
//!
//! The flow is plan, decide, execute. [`FileOperations::plan`] inspects the
//! filesystem read-only and lists every item and conflict; the UI asks the
//! user about each conflict; [`FileOperations::execute`] then runs with every
//! decision already made and never calls back to ask.

pub mod access;
pub mod admin_helper;
mod batch;
mod durable;
mod home_trash;
pub mod journal;
pub mod space;
pub mod trash;
pub mod trashinfo;
pub mod tree;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gio::prelude::*;

use crate::admin::{Scope, gfile};
use crate::archive::{ArchiveKind, CompressionLevel, CreateOptions, Password, PasswordProblem};
use crate::command::{CheckedCommand, Outcome, Value};

use batch::{Batch, Rest, Track};

/// Whether one job may use a password the window unlocked.
///
/// The UI's own jobs get [`PasswordAccess::Window`]. An agent or CLI request
/// gets [`PasswordAccess::Automation`]: it never reads a stored password, so
/// it is refused even while the window has the archive unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordAccess {
    Window,
    Automation,
}

pub use trash::{
    GioTrash, ObjectComparison, TrashBackend, TrashError, TrashFileKind, TrashFingerprint,
    TrashIdentity, TrashItem, TrashRevision, TrashTimestamp, TrashUri, TrashUriError, list_trash,
    list_trash_with,
};

/// The undo stack keeps at most this many records.
pub const MAX_UNDO: usize = 50;

/// Nautilus's `TRASH_TIME_EPSILON` (`nautilus-file-undo-operations.c:44`): a
/// `.trashinfo` deletion date within two seconds of the operation matches it.
const TRASH_TIME_EPSILON_SECS: i64 = 2;

/// The longest name the filesystem accepts, in bytes.
const MAX_NAME_BYTES: usize = 255;

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// One typed file operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Trash {
        paths: Vec<PathBuf>,
        scope: Scope,
    },
    Copy {
        paths: Vec<PathBuf>,
        to: PathBuf,
        scope: Scope,
        target_scope: Scope,
        /// P2bt: Copy as Administrator from the "Can't copy" dialog: the
        /// administrator helper ([`admin_helper`]) copies, one password
        /// prompt, and the copies are the user's. An administrator tab's own
        /// copies keep GVfs (`false`).
        helper: bool,
    },
    Move {
        paths: Vec<PathBuf>,
        to: PathBuf,
        scope: Scope,
        target_scope: Scope,
    },
    Rename {
        path: PathBuf,
        name: String,
        scope: Scope,
    },
    NewFolder {
        name: String,
        in_folder: PathBuf,
        scope: Scope,
    },
    /// Create one zero-byte file. The create itself is exclusive and happens
    /// only at execution time.
    NewFile {
        name: String,
        in_folder: PathBuf,
        scope: Scope,
    },
    /// Pack the selected paths into a new archive beside them. The name carries
    /// the format's extension, and `kind` is one A1 can create.
    Compress {
        paths: Vec<PathBuf>,
        name: String,
        kind: ArchiveKind,
        scope: Scope,
    },
    /// Write entries from one archive into a folder. `entries` are inner
    /// archive paths; empty means the whole archive. Planning fills `wrap`
    /// with the folder name the smart rule chose, never the caller.
    Extract {
        archive: PathBuf,
        entries: Vec<OsString>,
        to: PathBuf,
        wrap: Option<OsString>,
        scope: Scope,
    },
    /// Gimbal's own private job for opening one file inside an archive: it
    /// writes a read-only copy under the archive-open cache and the window
    /// launches that copy. It has no undo record and never appears in a menu.
    OpenArchiveEntry {
        archive: PathBuf,
        entry: OsString,
        app: Option<String>,
        chooser: bool,
        scope: Scope,
    },
    /// Gimbal's own private job for handing archive entries to another
    /// application: it extracts the named entries into one fresh folder under
    /// the archive-out cache. It has no undo record and never appears in a
    /// menu; the content provider submits it when another app asks for a file
    /// format.
    ExportArchiveEntries {
        archive: PathBuf,
        entries: Vec<OsString>,
        scope: Scope,
    },
    /// Permanently delete native paths. The UI only builds this after its
    /// irreversible-operation confirmation.
    DeletePermanent {
        paths: Vec<PathBuf>,
        scope: Scope,
        /// P2bt: Delete as Administrator from the "Can't delete" dialog: one
        /// pkexec helper for the whole job ([`admin_helper`]), with its guard
        /// rails. An administrator tab's own Delete keeps GVfs (`false`).
        helper: bool,
    },
    Restore {
        items: Vec<TrashIdentity>,
    },
    EmptyTrash,
    /// Permanently delete exactly this selected, validated snapshot. It never
    /// means the whole Trash and never scans for other entries.
    DeleteSelected {
        items: Vec<TrashIdentity>,
    },
    Undo,
    /// Continue a copy, move or delete that a stopped process left in its
    /// journal (P2bn). Only the window builds it, from its own question.
    ResumeJob {
        journal: PathBuf,
    },
    /// Remove what a stopped job left half-done (Gimbal's partial files and
    /// trash reservations), never an original or a finished copy (P2bn).
    /// Only the window builds it.
    CleanUpJob {
        journal: PathBuf,
    },
    /// P2bs: make these trees the current user's. As administrator
    /// (`Scope::Admin`, through GVfs's `admin://`) every entry's owner and
    /// group become the user's and owner read/write (search on folders) is
    /// added; as the user (`Scope::User`, the user's own files) only the
    /// owner bits are added. Links are changed themselves, never followed.
    /// Only the window builds it, from the blocked-job dialog.
    TakeOwnership {
        paths: Vec<PathBuf>,
        scope: Scope,
    },
}

impl Request {
    /// Whether this request moves rather than copies.
    pub fn is_move(&self) -> bool {
        matches!(self, Request::Move { .. })
    }

    /// A one-line description for a dry-run plan.
    pub fn summary(&self) -> String {
        match self {
            Request::Trash { paths, .. } => format!("trash {} item(s)", paths.len()),
            Request::Copy { paths, to, .. } => {
                format!("copy {} item(s) to {}", paths.len(), to.display())
            }
            Request::Move { paths, to, .. } => {
                format!("move {} item(s) to {}", paths.len(), to.display())
            }
            Request::Rename { path, name, .. } => {
                format!("rename {} to {name}", path.display())
            }
            Request::NewFolder {
                name, in_folder, ..
            } => {
                format!("create folder {name} in {}", in_folder.display())
            }
            Request::NewFile {
                name, in_folder, ..
            } => {
                format!("create file {name} in {}", in_folder.display())
            }
            Request::Compress { paths, name, .. } => {
                format!("compress {} item(s) into {name}", paths.len())
            }
            Request::Extract {
                archive,
                entries,
                to,
                ..
            } => {
                let what = if entries.is_empty() {
                    "the whole archive".to_string()
                } else {
                    format!("{} item(s)", entries.len())
                };
                format!(
                    "extract {what} from {} to {}",
                    archive.display(),
                    to.display()
                )
            }
            Request::OpenArchiveEntry { archive, entry, .. } => format!(
                "open {} from {}",
                entry.to_string_lossy(),
                archive.display()
            ),
            Request::ExportArchiveEntries {
                archive, entries, ..
            } => format!(
                "prepare {} item(s) from {} for another app",
                entries.len(),
                archive.display()
            ),
            Request::DeletePermanent { paths, .. } => {
                format!("permanently delete {} item(s)", paths.len())
            }
            Request::Restore { items } => format!("restore {} item(s)", items.len()),
            Request::EmptyTrash => "empty the trash".to_string(),
            Request::DeleteSelected { items } => {
                format!("permanently delete {} selected item(s)", items.len())
            }
            Request::Undo => "undo the last file operation".to_string(),
            Request::ResumeJob { .. } => "resume an interrupted job".to_string(),
            Request::CleanUpJob { .. } => "clean up after an interrupted job".to_string(),
            Request::TakeOwnership { paths, .. } => {
                format!("take ownership of {} item(s)", paths.len())
            }
        }
    }

    /// Whether this operation permanently deletes Trash items and therefore
    /// requires its own human confirmation.
    pub fn needs_permanent_confirmation(&self) -> bool {
        matches!(self, Request::EmptyTrash | Request::DeleteSelected { .. })
    }

    /// The source-side access scope. Trash operations are always the user's
    /// own backend and are reported as `User`.
    pub fn scope(&self) -> Scope {
        match self {
            Request::Trash { scope, .. }
            | Request::Rename { scope, .. }
            | Request::NewFolder { scope, .. }
            | Request::NewFile { scope, .. }
            | Request::Compress { scope, .. }
            | Request::Extract { scope, .. }
            | Request::OpenArchiveEntry { scope, .. }
            | Request::ExportArchiveEntries { scope, .. }
            | Request::DeletePermanent { scope, .. }
            | Request::TakeOwnership { scope, .. } => *scope,
            Request::Copy { scope, .. } | Request::Move { scope, .. } => *scope,
            Request::Restore { .. }
            | Request::EmptyTrash
            | Request::DeleteSelected { .. }
            | Request::Undo
            | Request::ResumeJob { .. }
            | Request::CleanUpJob { .. } => Scope::User,
        }
    }

    /// The destination-side scope for a copy or move, otherwise the source's.
    pub fn target_scope(&self) -> Scope {
        match self {
            Request::Copy { target_scope, .. } | Request::Move { target_scope, .. } => {
                *target_scope
            }
            _ => self.scope(),
        }
    }

    /// Fill the scopes after the UI has resolved the source and destination
    /// tabs. Undo and Trash commands carry their own history and backend.
    pub fn with_scopes(mut self, scope: Scope, target_scope: Scope) -> Self {
        match &mut self {
            Request::Trash { scope: source, .. }
            | Request::Rename { scope: source, .. }
            | Request::NewFolder { scope: source, .. }
            | Request::NewFile { scope: source, .. }
            | Request::Compress { scope: source, .. }
            | Request::Extract { scope: source, .. }
            | Request::OpenArchiveEntry { scope: source, .. }
            | Request::ExportArchiveEntries { scope: source, .. }
            | Request::DeletePermanent { scope: source, .. }
            | Request::TakeOwnership { scope: source, .. } => {
                *source = scope;
            }
            Request::Copy {
                scope: source,
                target_scope: target,
                ..
            }
            | Request::Move {
                scope: source,
                target_scope: target,
                ..
            } => {
                *source = scope;
                *target = target_scope;
            }
            Request::Restore { .. }
            | Request::EmptyTrash
            | Request::DeleteSelected { .. }
            | Request::Undo
            | Request::ResumeJob { .. }
            | Request::CleanUpJob { .. } => {}
        }
        self
    }
}

/// A `Files` command whose context paths were not filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    MissingArgument(&'static str),
    /// The arguments name a combination one request cannot carry, for example
    /// archive entries from two different archives.
    Unsupported(String),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestError::MissingArgument(name) => {
                write!(f, "the handler did not fill the `{name}` argument")
            }
            RequestError::Unsupported(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for RequestError {}

/// What a copy selection is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopySources {
    /// Ordinary paths on disk.
    Files(Vec<PathBuf>),
    /// Entries inside one archive, named by their inner paths.
    Archive {
        archive: PathBuf,
        entries: Vec<OsString>,
    },
}

/// Split a copy or drag selection into real files or one archive's entries.
///
/// A through-path's first regular-file component is the archive; its non-empty
/// remainder is the entry. Real files (including an archive file itself, whose
/// remainder is empty) stay ordinary sources. Two archives, or a mix of
/// archive entries and real files, are one sentence, never a partial job.
pub fn classify_copy_sources(paths: &[PathBuf]) -> Result<CopySources, String> {
    let mut archive: Option<PathBuf> = None;
    let mut entries = Vec::new();
    let mut files = Vec::new();

    for path in paths {
        // A path that exists on disk is a real file, never an entry: an entry's
        // through-path runs through a regular file and can't exist. This keeps
        // a large ordinary paste to one stat per source instead of a walk.
        let on_disk = fs::symlink_metadata(path).is_ok();
        match (!on_disk)
            .then(|| crate::archive::split_path(path))
            .flatten()
        {
            Some((found, inner)) if !inner.as_os_str().is_empty() => {
                if let Some(previous) = &archive
                    && previous != &found
                {
                    return Err("Copy from one archive at a time".to_string());
                }
                if !files.is_empty() {
                    return Err("Copy from one archive at a time".to_string());
                }
                archive = Some(found);
                entries.push(inner.into_os_string());
            }
            _ => {
                if archive.is_some() {
                    return Err("Copy from one archive at a time".to_string());
                }
                files.push(path.clone());
            }
        }
    }

    match archive {
        Some(archive) => {
            // Two paths into one folder (`docs` and `docs/a.txt`) would extract
            // the same entry twice. Keep the shallower one.
            let mut unique: Vec<OsString> = Vec::new();
            for entry in entries {
                let candidate = Path::new(&entry);
                if unique.iter().any(|kept| {
                    let kept = Path::new(kept);
                    candidate == kept || candidate.starts_with(kept)
                }) {
                    continue;
                }
                unique.retain(|kept| !Path::new(kept).starts_with(candidate));
                unique.push(entry);
            }
            Ok(CopySources::Archive {
                archive,
                entries: unique,
            })
        }
        None => Ok(CopySources::Files(files)),
    }
}

/// Map one checked `Files` command to its request.
///
/// `Ok(None)` means the command is not a file operation (for example
/// `preview.save`, which belongs to a later brief). A `Files` command whose
/// handler did not fill a context path is an error, never a guess.
pub fn request_for(command: &CheckedCommand) -> Result<Option<Request>, RequestError> {
    let paths = || match command.get("paths") {
        Some(Value::Paths(paths)) if !paths.is_empty() => Ok(paths.clone()),
        _ => Err(RequestError::MissingArgument("paths")),
    };
    let path = |name: &'static str| match command.get(name) {
        Some(Value::Path(path)) => Ok(path.clone()),
        _ => Err(RequestError::MissingArgument(name)),
    };
    let text = |name: &'static str| match command.get(name) {
        Some(Value::Text(text)) => Ok(text.clone()),
        _ => Err(RequestError::MissingArgument(name)),
    };
    let trash_items = || match command.get("items") {
        Some(Value::TrashItems(items)) if !items.is_empty() => Ok(items
            .iter()
            .map(|uri| TrashIdentity::new(uri.clone(), None, None, None))
            .collect()),
        _ => Err(RequestError::MissingArgument("items")),
    };

    let request = match command.name() {
        "file.trash" => Request::Trash {
            paths: paths()?,
            scope: Scope::User,
        },
        "file.copy" => {
            let paths = paths()?;
            let to = path("to")?;
            match classify_copy_sources(&paths).map_err(RequestError::Unsupported)? {
                CopySources::Archive { archive, entries } => Request::Extract {
                    archive,
                    entries,
                    to,
                    wrap: None,
                    scope: Scope::User,
                },
                CopySources::Files(paths) => Request::Copy {
                    paths,
                    to,
                    scope: Scope::User,
                    target_scope: Scope::User,
                    helper: false,
                },
            }
        }
        "file.move" => Request::Move {
            paths: paths()?,
            to: path("to")?,
            scope: Scope::User,
            target_scope: Scope::User,
        },
        "file.rename" => Request::Rename {
            path: path("path")?,
            name: text("name")?,
            scope: Scope::User,
        },
        "file.new-folder" => Request::NewFolder {
            name: text("name")?,
            in_folder: path("in")?,
            scope: Scope::User,
        },
        "file.new-file" => Request::NewFile {
            name: text("name")?,
            in_folder: path("in")?,
            scope: Scope::User,
        },
        "file.extract" => {
            let paths = paths()?;
            let (archive, entries) =
                match classify_copy_sources(&paths).map_err(RequestError::Unsupported)? {
                    CopySources::Archive { archive, entries } => (archive, entries),
                    CopySources::Files(files) => {
                        if files.len() != 1 {
                            return Err(RequestError::Unsupported(
                                "Extract one archive at a time from this caller.".to_string(),
                            ));
                        }
                        (files[0].clone(), Vec::new())
                    }
                };
            let to = match command.get("to") {
                Some(Value::Path(to)) => to.clone(),
                _ => archive
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("/")),
            };
            Request::Extract {
                archive,
                entries,
                to,
                wrap: None,
                scope: Scope::User,
            }
        }
        "file.compress" => {
            let kind = match command.get("format") {
                Some(Value::Choice("7z")) => ArchiveKind::SevenZ,
                Some(Value::Choice("tar.gz")) => ArchiveKind::TarGz,
                Some(Value::Choice("tar.xz")) => ArchiveKind::TarXz,
                _ => ArchiveKind::Zip,
            };
            let name = compress_file_name(&text("name")?, kind);
            Request::Compress {
                paths: paths()?,
                name,
                kind,
                scope: Scope::User,
            }
        }
        "trash.restore" => Request::Restore {
            items: trash_items()?,
        },
        "trash.empty" => Request::EmptyTrash,
        "trash.delete-permanently" => Request::DeleteSelected {
            items: trash_items()?,
        },
        "file.undo" => Request::Undo,
        _ => return Ok(None),
    };

    Ok(Some(request))
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

/// Whether `name` is one legal path component: not empty, no `/`, no NUL,
/// not `.` or `..`, and at most 255 bytes.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
}

/// Archive extensions a typed name may already carry. The longest compound
/// forms come first, so `photos.tar.gz` loses the whole suffix rather than
/// only `.gz`.
const ARCHIVE_EXTENSIONS: &[&str] = &[
    "tar.bz2", "tar.zst", "tar.gz", "tar.xz", "tbz2", "tzst", "tgz", "txz", "tar", "zip", "7z",
];

/// The file name a compress request writes, with exactly one archive
/// extension.
///
/// A name that already ends in the chosen format's extension is left alone
/// (`a.zip` stays `a.zip`). A name that ends in another archive extension has
/// that extension replaced (`photos.tar` with tar.gz becomes
/// `photos.tar.gz`, and `photos.zip` with 7z becomes `photos.7z`) instead of
/// doubling it. An invalid name is returned untouched so planning can refuse
/// it with the normal name error.
pub fn compress_file_name(name: &str, kind: ArchiveKind) -> String {
    if !is_valid_name(name) {
        return name.to_string();
    }

    let extension = kind.extension();
    let own = format!(".{extension}");
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(&own) {
        return name.to_string();
    }

    let stem = ARCHIVE_EXTENSIONS
        .iter()
        .find_map(|candidate| {
            let suffix = format!(".{candidate}");
            (lower.len() > suffix.len() && lower.ends_with(&suffix))
                .then(|| &name[..name.len() - suffix.len()])
        })
        .unwrap_or(name);
    format!("{stem}.{extension}")
}

/// The default name stem for a Compress… selection.
///
/// One item uses its own name without the last extension, or without its
/// whole archive extension (`photos/` becomes `photos`, `report.pdf` becomes
/// `report`, `a.tar.gz` becomes `a`). Several items use the shared
/// parent folder's name, or `Archive` when that has none (the root, or a path
/// with no parent).
pub fn default_compress_stem(paths: &[PathBuf]) -> String {
    if let [path] = paths {
        let is_folder = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
        if is_folder {
            return path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Archive".to_string());
        }
        // An archive loses its whole archive extension (`a.tar.gz` → `a`), so
        // the suggestion is never `a.tar.zip`.
        if let Some(name) = path.file_name().map(|name| name.to_string_lossy()) {
            let lower = name.to_ascii_lowercase();
            let archive_stem = ARCHIVE_EXTENSIONS.iter().find_map(|extension| {
                let suffix = format!(".{extension}");
                (lower.len() > suffix.len() && lower.ends_with(&suffix))
                    .then(|| name[..name.len() - suffix.len()].to_string())
            });
            if let Some(stem) = archive_stem {
                return stem;
            }
        }
        if let Some(stem) = path.file_stem() {
            return stem.to_string_lossy().into_owned();
        }
    }

    paths
        .first()
        .and_then(|path| path.parent())
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Archive".to_string())
}

/// The `n`th `KeepBoth` name: `name (copy).ext`, then `name (copy 2).ext`. A
/// folder's name has no extension, a tar's compression is part of its own
/// (`a (copy).tar.gz`), and a name that would get too long is shortened before
/// the "(copy)".
pub(crate) fn copy_name(name: &OsStr, number: usize, is_folder: bool) -> OsString {
    let mut ending = OsString::from(if number == 0 {
        " (copy)".to_string()
    } else {
        format!(" (copy {})", number + 1)
    });
    let mut stem = name;
    if !is_folder {
        let (before, extension) = split_extension(name);
        // An "extension" that leaves no room for a name isn't one.
        if ending.len() + 1 + extension.len() < MAX_NAME_BYTES / 2 {
            stem = before;
            if !extension.is_empty() {
                ending.push(".");
                ending.push(extension);
            }
        }
    }
    let mut result = durable::shortened(stem, MAX_NAME_BYTES - ending.len()).to_os_string();
    result.push(ending);
    result
}

/// A file name's stem and extension; `tar.gz` and the like are one extension.
fn split_extension(name: &OsStr) -> (&OsStr, &OsStr) {
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(name);
    let (Some(mut stem), Some(mut extension)) = (path.file_stem(), path.extension()) else {
        return (name, OsStr::new(""));
    };
    let inner = Path::new(stem);
    if inner
        .extension()
        .is_some_and(|inner| inner.eq_ignore_ascii_case("tar"))
        && let Some(before) = inner.file_stem()
    {
        stem = before;
        extension = OsStr::from_bytes(&name.as_bytes()[before.len() + 1..]);
    }
    (stem, extension)
}

/// The first free `KeepBoth` target for `target`, honouring names reserved by
/// earlier items in the same run. `is_folder` is about the item that gets the
/// name.
fn free_copy_name(
    target: &Path,
    reserved: &HashSet<PathBuf>,
    scope: Scope,
    is_folder: bool,
) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .ok_or_else(|| "the target has no folder".to_string())?;
    let name = target
        .file_name()
        .ok_or_else(|| "the target has no name".to_string())?;

    for number in 0..10_000 {
        let candidate = parent.join(copy_name(name, number, is_folder));
        if !path_exists(&candidate, scope) && !reserved.contains(&candidate) {
            return Ok(candidate);
        }
    }

    Err("no free name for the copy was found".to_string())
}

// ---------------------------------------------------------------------------
// Plans
// ---------------------------------------------------------------------------

/// What a plan step does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Trash,
    Copy,
    Move,
    Rename,
    NewFolder,
    NewFile,
    Compress,
    Extract,
    /// Write the read-only cache copy for opening one archive entry. It is a
    /// private job, never a catalogue command.
    Open,
    /// Write a copy of one archive entry into the archive-out cache for
    /// another application. Also private, never a catalogue command.
    Export,
    Restore,
    Empty,
    /// Permanent deletion of one selected Trash item. It is a different
    /// operation kind from Empty Trash so results and confirmation scopes stay
    /// distinct.
    DeleteSelected,
    /// Permanent deletion of a native path through its tab's scope.
    PermanentDelete,
    /// P2bs: make a tree the user's (see `Request::TakeOwnership`).
    TakeOwnership,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Trash => "trash",
            Action::Copy => "copy",
            Action::Move => "move",
            Action::Rename => "rename",
            Action::NewFolder => "new-folder",
            Action::NewFile => "new-file",
            Action::Compress => "compress",
            Action::Extract => "extract",
            Action::Open => "open",
            Action::Export => "export",
            Action::Restore => "restore",
            Action::Empty => "delete",
            Action::DeleteSelected => "delete selected",
            Action::PermanentDelete => "permanently delete",
            Action::TakeOwnership => "take ownership of",
        }
    }

    fn past(self) -> &'static str {
        match self {
            Action::Trash => "trashed",
            Action::Copy => "copied",
            Action::Move => "moved",
            Action::Rename => "renamed",
            Action::NewFolder => "created",
            Action::NewFile => "created",
            Action::Compress => "compressed",
            Action::Extract => "extracted",
            Action::Open => "opened",
            Action::Export => "prepared",
            Action::Restore => "restored",
            Action::Empty => "deleted",
            Action::DeleteSelected => "deleted",
            Action::PermanentDelete => "deleted",
            Action::TakeOwnership => "made yours",
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A problem a plan found for one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// The copy's or move's target already exists; the menu decides.
    TargetExists,
    /// Nothing is at the target yet, but an earlier item of this job goes
    /// there: two picked items have one name. The menu decides.
    AnotherItem,
    /// The target exists and holds an item of this job (`Project/Project`
    /// moved up beside itself). The menu decides, but Replace is refused: it
    /// would trash the item with the target.
    TargetHoldsSource,
    /// A folder is being copied or moved into itself. Always refused.
    FolderIntoItself,
    /// A move names the folder the item is already in. Always refused.
    AlreadyThere,
    /// The source is missing. Always refused.
    MissingSource,
    /// A rename, new-folder or new-file name is not a legal path component.
    InvalidName,
    /// A rename, new-folder or new-file target already exists. Always refused.
    NameTaken,
    /// The destination folder is missing or is not a folder.
    MissingDestination,
    /// A restore's original location is not in the item's metadata.
    MissingOriginal,
    /// A restore's original parent folder is gone or is not a folder.
    MissingParent,
    /// A restore's original parent folder exists but is not writable.
    ParentNotWritable,
    /// An undo item or a trash entry changed under its identity.
    Changed,
    /// A selected trash entry has no complete supported identity, so it can
    /// never be admitted to permanent deletion from a snapshot.
    Unverified,
    /// An undo folder is no longer empty.
    NotEmpty,
    /// An undo would trash items in an administrator location, which has no
    /// trash. Refused rather than deleted permanently: the copies may have
    /// been edited since. The user can delete them, behind a confirmation.
    NoAdminTrash,
    /// Deleting this item copies it into the Trash on the main drive, and the
    /// main drive hasn't room for everything being deleted (P2bm). The UI
    /// offers Delete Permanently behind two questions; the agent and CLI get
    /// this refusal.
    NoRoomInTrash,
}

impl Conflict {
    /// Whether the conflict is one the menu can decide (`Skip`, `KeepBoth`,
    /// `Replace`, `Cancel`). Every other conflict is refused for its item and
    /// cannot be overridden.
    pub fn needs_decision(self) -> bool {
        matches!(
            self,
            Conflict::TargetExists | Conflict::AnotherItem | Conflict::TargetHoldsSource
        )
    }

    /// Whether `decision` may be carried out for this conflict.
    fn allows(self, decision: Decision) -> bool {
        self != Conflict::TargetHoldsSource || decision != Decision::Replace
    }

    /// How the conflict reads in a plan and in a refusal.
    pub fn text(self) -> &'static str {
        match self {
            Conflict::TargetExists => "the target exists",
            Conflict::AnotherItem => "another item of this job has the same name",
            Conflict::TargetHoldsSource => {
                "the target exists and holds the item itself, so it can't be replaced"
            }
            Conflict::FolderIntoItself => "the folder is inside itself",
            Conflict::AlreadyThere => "the item is already in that folder",
            Conflict::MissingSource => "the source is missing",
            Conflict::InvalidName => "the name is invalid",
            Conflict::NameTaken => "the name is taken",
            Conflict::MissingDestination => "the destination folder is missing",
            Conflict::MissingOriginal => "the original location is unknown",
            Conflict::MissingParent => "Original folder no longer exists",
            Conflict::ParentNotWritable => "the original folder is not writable",
            Conflict::Changed => "the item changed",
            Conflict::Unverified => "Cannot verify this Trash item is unchanged",
            Conflict::NotEmpty => "the folder is not empty",
            Conflict::NoAdminTrash => {
                "an administrator folder has no trash; delete it yourself to undo"
            }
            Conflict::NoRoomInTrash => "there isn't room for it in the Trash on the main drive",
        }
    }
}

/// The unique key for one plan item in the conflict menu.
///
/// A restore's original destination is not unique: several trashed versions
/// can share one original path. Its key is therefore the typed trash URI,
/// while the destination stays in `Step::target` for display. Ordinary
/// copy, move, rename and undo items keep their path key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemKey {
    Path(PathBuf),
    Trash(TrashUri),
}

impl ItemKey {
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self::Path(path.into())
    }

    pub fn trash(uri: TrashUri) -> Self {
        Self::Trash(uri)
    }

    pub fn as_path(&self) -> Option<&Path> {
        match self {
            ItemKey::Path(path) => Some(path),
            ItemKey::Trash(_) => None,
        }
    }

    /// The name the conflict dialog shows when a step has no destination.
    pub fn display_name(&self) -> String {
        match self {
            ItemKey::Path(path) => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            ItemKey::Trash(uri) => uri.name().to_string_lossy().into_owned(),
        }
    }
}

impl fmt::Display for ItemKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ItemKey::Path(path) => f.write_str(&path.display().to_string()),
            ItemKey::Trash(uri) => f.write_str(uri.as_str()),
        }
    }
}

impl From<PathBuf> for ItemKey {
    fn from(path: PathBuf) -> Self {
        ItemKey::Path(path)
    }
}

impl From<&PathBuf> for ItemKey {
    fn from(path: &PathBuf) -> Self {
        ItemKey::Path(path.clone())
    }
}

impl From<&Path> for ItemKey {
    fn from(path: &Path) -> Self {
        ItemKey::Path(path.to_path_buf())
    }
}

impl From<&ItemKey> for ItemKey {
    fn from(key: &ItemKey) -> Self {
        key.clone()
    }
}

impl From<TrashUri> for ItemKey {
    fn from(uri: TrashUri) -> Self {
        ItemKey::Trash(uri)
    }
}

/// One item in a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub action: Action,
    /// The item being acted on: the source of a copy or move, the file being
    /// renamed, the containing folder of a new folder, or the trash entry
    /// being restored.
    pub source: Option<PathBuf>,
    /// Where the item goes, when it goes anywhere. For a restore this is the
    /// original destination used for display; the decision key is separate.
    pub target: Option<PathBuf>,
    pub conflict: Option<Conflict>,
    /// A copy into its own folder always gets a `(copy)` name and is not a
    /// conflict.
    pub keep_both: bool,
    /// A restore or permanent-deletion step is identified by its trash URI,
    /// never by a `PathBuf` containing `trash:///`.
    pub trash: Option<TrashIdentity>,
}

impl Step {
    /// The unique key for the conflict menu. A restore uses its trash URI, so
    /// two versions of the same original path still get two questions. Every
    /// other step uses its source path (or the target of an undo restore).
    pub fn decision_key(&self) -> Option<ItemKey> {
        if self.action == Action::Restore {
            if let Some(trash) = &self.trash {
                return Some(ItemKey::Trash(trash.uri().clone()));
            }
            return self.target.clone().map(ItemKey::Path);
        }
        self.source.clone().map(ItemKey::Path)
    }
}

/// A read-only plan for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    request: Request,
    steps: Vec<Step>,
    undo: Option<UndoRecord>,
    problem: Option<String>,
    /// Set when the plan stopped for a password; the worker asks the window
    /// instead of reporting a plain refusal.
    password_need: Option<PasswordProblem>,
    scope: Scope,
    target_scope: Scope,
    /// Set when deleting needs more room in the Trash on the main drive than
    /// it has (P2bm).
    trash_room: Option<TrashRoom>,
}

/// What a delete needs in the Trash on the main drive, when it doesn't fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashRoom {
    /// The bytes copied there: the items on other drives.
    pub needed: u64,
    /// Free on the main drive.
    pub free: u64,
    /// The items that would be copied, which have the `NoRoomInTrash`
    /// conflict.
    pub paths: Vec<PathBuf>,
}

/// Room kept free on the main drive by a delete that copies into its Trash:
/// the larger of 1 GiB and 1% of the drive (P2bl's margin).
const TRASH_MARGIN_MIN: u64 = 1 << 30;
const TRASH_MARGIN_PERCENT: u64 = 1;

/// Whether `needed` bytes fit in `free` with the margin of a drive of `size`.
pub fn trash_fits(needed: u64, free: u64, size: u64) -> bool {
    let margin = TRASH_MARGIN_MIN.max(size / 100 * TRASH_MARGIN_PERCENT);
    needed.saturating_add(margin) <= free
}

impl Plan {
    /// Set when the Trash on the main drive hasn't room for this delete.
    pub fn trash_room(&self) -> Option<&TrashRoom> {
        self.trash_room.as_ref()
    }

    pub fn request(&self) -> &Request {
        &self.request
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    pub fn target_scope(&self) -> Scope {
        self.target_scope
    }

    /// Whether this plan acts through GVfs's administrator backend.
    pub fn is_admin(&self) -> bool {
        self.scope == Scope::Admin || self.target_scope == Scope::Admin
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// A read-only plan could not be built, for example because the trash
    /// backend is unavailable. A handler refuses the whole request.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Why the plan needs the password dialog, when it does.
    pub fn password_need(&self) -> Option<PasswordProblem> {
        self.password_need
    }

    /// The immutable snapshot a `trash.empty` confirmation covers.
    pub fn empty_confirmation(&self) -> Option<EmptyConfirmation> {
        (self.request == Request::EmptyTrash).then(|| EmptyConfirmation {
            fingerprint: empty_fingerprint(self),
        })
    }

    /// The immutable snapshot a `trash.delete-permanently` confirmation covers.
    /// It is a different type from [`EmptyConfirmation`], so an Empty Trash
    /// approval cannot authorise selected deletion or the reverse.
    pub fn selected_confirmation(&self) -> Option<SelectedConfirmation> {
        matches!(self.request, Request::DeleteSelected { .. }).then(|| SelectedConfirmation {
            fingerprint: selected_fingerprint(self),
        })
    }

    /// The steps whose conflict needs a menu answer, in plan order.
    pub fn decisions(&self) -> impl Iterator<Item = &Step> {
        self.steps
            .iter()
            .filter(|step| step.conflict.is_some_and(Conflict::needs_decision))
    }

    /// The dry-run text the handler returns: one header and one line per
    /// step. Nothing is written by producing it.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("dry run: {}", self.request.summary())];
        if let Some(problem) = &self.problem {
            lines.push(format!("cannot plan: {problem}"));
        }
        if self.steps.is_empty() {
            lines.push("nothing to do".to_string());
        }
        for step in &self.steps {
            let mut line = step.action.as_str().to_string();
            if let Some(trash) = &step.trash {
                line.push(' ');
                line.push_str(trash.uri().as_str());
            } else if let Some(source) = &step.source {
                line.push(' ');
                line.push_str(&source.display().to_string());
            }
            if let Some(target) = &step.target {
                line.push_str(" -> ");
                line.push_str(&target.display().to_string());
            }
            if step.keep_both {
                line.push_str(" [(copy) name]");
            }
            if let Some(conflict) = step.conflict {
                line.push_str(" [");
                line.push_str(conflict.text());
                line.push(']');
            }
            lines.push(line);
        }
        lines
    }

    /// The dry-run outcome a command handler can return directly.
    pub fn dry_run_outcome(&self) -> Outcome {
        Outcome::DryRun(self.lines())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Leave the item out.
    Skip,
    /// Name the new item `name (copy).ext`, then `(copy 2)`, and so on.
    KeepBoth,
    /// Trash the existing target first, then do the operation.
    Replace,
    /// Run nothing at all.
    Cancel,
}

/// The menu's answers for the conflicts in one plan.
///
/// This is a pure value: the UI answers on the main thread, then hands the
/// finished `Decisions` to a worker thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decisions {
    items: Vec<ItemKey>,
    answers: BTreeMap<ItemKey, Decision>,
    cancelled: bool,
}

impl Decisions {
    /// An empty set of answers for these conflicting items.
    pub fn new(items: impl IntoIterator<Item = ItemKey>) -> Self {
        let mut unique = Vec::new();
        for item in items {
            if !unique.contains(&item) {
                unique.push(item);
            }
        }
        Self {
            items: unique,
            answers: BTreeMap::new(),
            cancelled: false,
        }
    }

    /// Answers that run nothing at all, as a Cancel would.
    pub fn cancel_all() -> Self {
        Self {
            cancelled: true,
            ..Self::default()
        }
    }

    /// The answers needed by a plan.
    pub fn from_plan(plan: &Plan) -> Self {
        Self::new(plan.decisions().filter_map(Step::decision_key))
    }

    /// Record one answer. With `apply_to_all`, the decision also covers every
    /// conflict that has no answer yet; an earlier, different answer stays.
    pub fn answer(&mut self, item: impl Into<ItemKey>, decision: Decision, apply_to_all: bool) {
        let item = item.into();
        if !self.items.iter().any(|candidate| candidate == &item) {
            return;
        }

        self.answers.insert(item.clone(), decision);
        if decision == Decision::Cancel {
            self.cancelled = true;
            return;
        }

        if apply_to_all {
            for conflict in &self.items {
                self.answers.entry(conflict.clone()).or_insert(decision);
            }
        }
    }

    /// The next conflict the menu should show, or `None` when every item has
    /// an answer or the user cancelled.
    pub fn next_unanswered(&self) -> Option<&ItemKey> {
        if self.cancelled {
            return None;
        }
        self.items
            .iter()
            .find(|item| !self.answers.contains_key(*item))
    }

    pub fn decision_for(&self, item: &ItemKey) -> Option<Decision> {
        self.answers.get(item).copied()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Whether every conflict has an answer, or the user cancelled.
    pub fn is_complete(&self) -> bool {
        self.cancelled
            || self
                .items
                .iter()
                .all(|item| self.answers.contains_key(item))
    }
}

/// The result of the human confirmation for one immutable empty plan. The
/// worker creates it only after the destructive dialog's response; `execute`
/// never builds one on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyConfirmation {
    fingerprint: u64,
}

impl EmptyConfirmation {
    /// Bind a confirmation to exactly this plan. The plan is the snapshot; a
    /// fresh listing that has gained items is a different plan.
    pub fn for_plan(plan: &Plan) -> Option<Self> {
        plan.empty_confirmation()
    }

    fn matches(self, plan: &Plan) -> bool {
        plan.request == Request::EmptyTrash && self.fingerprint == empty_fingerprint(plan)
    }
}

fn empty_fingerprint(plan: &Plan) -> u64 {
    let mut hasher = DefaultHasher::new();
    for step in &plan.steps {
        step.trash.hash(&mut hasher);
    }
    hasher.finish()
}

/// The result of the human confirmation for one immutable selected-item plan.
/// The worker creates it only after the destructive dialog's response; `execute`
/// never builds one on its own. The operation kind is part of the fingerprint,
/// so an Empty Trash approval can never stand in for selected deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedConfirmation {
    fingerprint: u64,
}

impl SelectedConfirmation {
    /// Bind a confirmation to exactly this selected plan, including every
    /// identity and its fingerprint. A different set is a different plan.
    pub fn for_plan(plan: &Plan) -> Option<Self> {
        plan.selected_confirmation()
    }

    fn matches(self, plan: &Plan) -> bool {
        matches!(plan.request, Request::DeleteSelected { .. })
            && self.fingerprint == selected_fingerprint(plan)
    }
}

fn selected_fingerprint(plan: &Plan) -> u64 {
    let mut hasher = DefaultHasher::new();
    "trash.delete-permanently".hash(&mut hasher);
    for step in &plan.steps {
        step.trash.hash(&mut hasher);
    }
    hasher.finish()
}

// ---------------------------------------------------------------------------
// Progress, reports and errors
// ---------------------------------------------------------------------------

/// One progress update.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub items_done: usize,
    pub items_total: usize,
    /// Bytes copied so far, from GIO's own progress callback where it reports
    /// them, otherwise from the files' sizes.
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    /// Entries found so far while a big folder is still being counted, before
    /// any total is known (P2bt: "Counting… 12,345 items").
    pub counted: Option<u64>,
}

/// The outcome of one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemOutcome {
    Done,
    Skipped,
    /// A source A1 left out of a new archive, with its reason. It counts as
    /// skipped, but the details dialog can still say why.
    SkippedWith(String),
    Refused(String),
    Failed(String),
    Cancelled,
}

/// One line of a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemResult {
    pub action: Action,
    pub source: PathBuf,
    pub target: Option<PathBuf>,
    /// The trash identity for a restore or permanent deletion. This is never
    /// folded into `source` as a `trash:///` path.
    pub trash: Option<TrashIdentity>,
    pub outcome: ItemOutcome,
}

impl ItemResult {
    fn line(&self) -> String {
        let subject = match (&self.trash, &self.target) {
            (Some(trash), Some(target)) => {
                format!("{} -> {}", trash.uri().as_str(), target.display())
            }
            (Some(trash), None) => trash.uri().as_str().to_string(),
            (None, Some(target)) => format!("{} -> {}", self.source.display(), target.display()),
            (None, None) => self.source.display().to_string(),
        };
        match &self.outcome {
            ItemOutcome::Done => format!("{} {subject}", self.action.past()),
            ItemOutcome::Skipped => format!("skipped {subject}"),
            ItemOutcome::SkippedWith(reason) => format!("skipped {subject}: {reason}"),
            ItemOutcome::Refused(reason) => format!("refused {subject}: {reason}"),
            ItemOutcome::Failed(reason) => format!("failed {subject}: {reason}"),
            ItemOutcome::Cancelled => format!("cancelled {subject}"),
        }
    }
}

/// What one run actually did, item by item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub cancelled: bool,
    pub items: Vec<ItemResult>,
    /// Set when an item stopped for a password, so the window can ask and run
    /// the job again. It never contains the password itself.
    pub password_need: Option<PasswordProblem>,
    /// Set when a copy or move stopped because its target filesystem filled
    /// up (`ENOSPC`, by its code): the item it was writing, now incomplete
    /// (P2bl).
    pub no_space: Option<PathBuf>,
}

impl Report {
    /// One line per item.
    pub fn lines(&self) -> Vec<String> {
        self.items.iter().map(ItemResult::line).collect()
    }

    /// Whether every item that was attempted succeeded.
    pub fn all_succeeded(&self) -> bool {
        !self.cancelled
            && self.items.iter().all(|item| {
                matches!(
                    item.outcome,
                    ItemOutcome::Done | ItemOutcome::Skipped | ItemOutcome::SkippedWith(_)
                )
            })
    }

    pub fn password_need(&self) -> Option<PasswordProblem> {
        self.password_need
    }
}

/// Why `execute` refused to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecuteError {
    /// Conflicts remain with no menu answer (the CLI and agents always get
    /// this when a conflict exists).
    UnansweredConflicts(Vec<ItemKey>),
    /// `file.undo` with an empty stack.
    NothingToUndo,
    /// A permanent Trash deletion reached `execute` without the human
    /// confirmation.
    ConfirmationRequired,
    /// A confirmation token was not made for this exact plan.
    ConfirmationMismatch,
    /// `execute` is not the path for an empty plan.
    NotAnEmptyPlan,
    /// `execute_empty` was given a selected-item plan, or the reverse.
    NotASelectedPlan,
}

impl fmt::Display for ExecuteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecuteError::UnansweredConflicts(items) => {
                let names: Vec<String> = items.iter().map(|item| item.to_string()).collect();
                write!(
                    f,
                    "the operation has conflicts with no decision: {}",
                    names.join(", ")
                )
            }
            ExecuteError::NothingToUndo => f.write_str("there is nothing to undo"),
            ExecuteError::ConfirmationRequired => {
                f.write_str("permanently deleting Trash items needs the human confirmation step")
            }
            ExecuteError::ConfirmationMismatch => {
                f.write_str("the trash confirmation is for a different snapshot")
            }
            ExecuteError::NotAnEmptyPlan => f.write_str("this is not an empty-trash plan"),
            ExecuteError::NotASelectedPlan => {
                f.write_str("this is not a selected Trash deletion plan")
            }
        }
    }
}

impl std::error::Error for ExecuteError {}

// ---------------------------------------------------------------------------
// Undo records
// ---------------------------------------------------------------------------

/// One item GIO put in the trash, and enough to find it again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Trashed {
    /// Where an undo puts it: where it was trashed from, or where the same job
    /// had moved it from just before ([`RecordBuilder::replace`]).
    original: PathBuf,
    at: SystemTime,
    /// The `files/<name>` path discovered just after trashing. The undo
    /// still verifies the `.trashinfo` when the path is gone.
    entry: Option<PathBuf>,
    /// The device and inode of that entry when it was recorded. A later
    /// replacement at the same name must not make this record act on it.
    entry_dev: Option<u64>,
    entry_ino: Option<u64>,
}

/// One item a restore put back, with the identity of the restored object so
/// an undo refuses a replacement with the same name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Restored {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Restored {
    fn is_still_there(&self) -> bool {
        fs::symlink_metadata(&self.path)
            .map(|metadata| metadata.dev() == self.dev && metadata.ino() == self.ino)
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecordKind {
    Trash {
        items: Vec<Trashed>,
    },
    Copy {
        copies: Vec<PathBuf>,
        replaced: Vec<Trashed>,
    },
    Move {
        pairs: Vec<(PathBuf, PathBuf)>,
        /// Copies on another drive whose originals weren't removed, whole or
        /// not. Undo trashes them.
        arrived: Vec<PathBuf>,
        replaced: Vec<Trashed>,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    NewFolder {
        path: PathBuf,
    },
    /// One archive a Compress… wrote. Undo trashes it only while its size and
    /// modification time are the ones recorded here.
    Compress {
        archive: PathBuf,
        size: u64,
        modified: Option<SystemTime>,
    },
    Restore {
        items: Vec<Restored>,
        replaced: Vec<Trashed>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UndoRecord {
    kind: RecordKind,
    scope: Scope,
    target_scope: Scope,
}

impl RecordKind {
    fn is_empty(&self) -> bool {
        match self {
            RecordKind::Trash { items } => items.is_empty(),
            RecordKind::Copy { copies, replaced } => copies.is_empty() && replaced.is_empty(),
            RecordKind::Move {
                pairs,
                arrived,
                replaced,
            } => pairs.is_empty() && arrived.is_empty() && replaced.is_empty(),
            RecordKind::Restore { items, replaced } => items.is_empty() && replaced.is_empty(),
            RecordKind::Rename { .. }
            | RecordKind::NewFolder { .. }
            | RecordKind::Compress { .. } => false,
        }
    }

    /// Drop `Trashed` entries that an earlier restore or empty deleted. A
    /// recorded entry path is checked by device and inode, so a replacement
    /// with the same name is not mistaken for the recorded object. Only a
    /// record without an entry path falls back to the metadata heuristic.
    fn retain_live(&mut self, identities: &[TrashIdentity]) {
        let identity_matches = |trashed: &Trashed| {
            !identities.is_empty()
                && identities.iter().any(|identity| {
                    let original_matches = match identity.original() {
                        Some(original) => trashed.original == original,
                        None => true,
                    };
                    let date_matches = match identity.deleted_at() {
                        Some(date) => {
                            (unix_seconds(trashed.at) - date).abs() <= TRASH_TIME_EPSILON_SECS
                        }
                        None => true,
                    };
                    (original_matches && date_matches)
                        && (identity.original().is_some() || identity.deleted_at().is_some())
                })
        };
        let is_live = |trashed: &Trashed| {
            if let Some(entry) = &trashed.entry {
                return match fs::symlink_metadata(entry) {
                    Err(_) => false,
                    Ok(metadata) => match (trashed.entry_dev, trashed.entry_ino) {
                        (Some(dev), Some(ino)) => metadata.dev() == dev && metadata.ino() == ino,
                        _ => true,
                    },
                };
            }
            !identity_matches(trashed)
        };

        match self {
            RecordKind::Trash { items } => items.retain(is_live),
            RecordKind::Copy { replaced, .. } => replaced.retain(is_live),
            RecordKind::Move { replaced, .. } => replaced.retain(is_live),
            RecordKind::Restore { replaced, .. } => replaced.retain(is_live),
            RecordKind::Rename { .. }
            | RecordKind::NewFolder { .. }
            | RecordKind::Compress { .. } => {}
        }
    }
}

// ---------------------------------------------------------------------------
// The operations object
// ---------------------------------------------------------------------------

/// Owns the in-memory undo stack (at most [`MAX_UNDO`] records) and the trash
/// backend used for listing, restore and permanent deletion.
pub struct FileOperations {
    undo: VecDeque<UndoRecord>,
    trash: Box<dyn TrashBackend>,
    /// The last archive index a plan read, so the job that runs the plan
    /// doesn't read it again (P2bf live run: a 1 GB tar.xz was decoded once
    /// to plan, again to list inside `extract`, and only then unpacked, with
    /// no progress for the first two passes).
    archive_index: std::sync::Mutex<Option<CachedIndex>>,
    /// The UI process's unlocked passwords. A job reads one by archive key;
    /// nothing about it goes into a `Request`, a `Plan` or a `Report`.
    passwords: Arc<crate::archive::PasswordStore>,
    /// Where running copies, moves and deletes keep their journal (P2bn).
    /// `None` (tests, the CLI) keeps none.
    journal_dir: Option<PathBuf>,
}

/// An archive index with the file facts it was read from.
struct CachedIndex {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
    index: crate::archive::ArchiveIndex,
}

fn archive_facts(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

impl fmt::Debug for FileOperations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileOperations")
            .field("undo", &self.undo)
            .field("trash", &"trash backend")
            .finish()
    }
}

impl Default for FileOperations {
    fn default() -> Self {
        Self::new()
    }
}

impl FileOperations {
    pub fn new() -> Self {
        Self::with_password_store(Arc::new(crate::archive::PasswordStore::new()))
    }

    /// Build an operations object that reads the UI process's unlocked
    /// passwords from `passwords`. The worker thread and the window share the
    /// same store, so an unlock is visible to the next job without travelling
    /// through a request.
    pub fn with_password_store(passwords: Arc<crate::archive::PasswordStore>) -> Self {
        Self {
            undo: VecDeque::new(),
            trash: Box::new(GioTrash::new()),
            archive_index: std::sync::Mutex::new(None),
            passwords,
            journal_dir: None,
        }
    }

    /// Keep a journal of every copy, move and delete of the user's own files
    /// in `dir`, so the next launch can resume one the process didn't
    /// finish (P2bn). The window's worker turns this on.
    pub fn with_journal_dir(mut self, dir: PathBuf) -> Self {
        self.journal_dir = Some(dir);
        self
    }

    /// Clear what a killed Gimbal Files left behind and no resume needs: a copy
    /// on its way to the Trash, and a journal it was writing. To be called
    /// before the first job; it does nothing when journals are off.
    pub fn clear_leftovers(&self) {
        let Some(dir) = &self.journal_dir else {
            return;
        };
        journal::clear_unfinished_writes(dir);
        let recorded = journal::interrupted_jobs(dir)
            .into_iter()
            .flat_map(|job| job.record.items)
            .filter_map(|item| item.staging)
            .collect();
        home_trash::clear_leftovers(&recorded);
    }

    /// A journal for this plan, when journals are on and the plan copies,
    /// moves or deletes the user's own files. It's written when the first copy
    /// begins. Steps that won't run (refused or skipped) are recorded as
    /// skipped, so a resume never touches them.
    fn start_journal(&self, plan: &Plan, decisions: &Decisions) -> Track {
        let Some(dir) = &self.journal_dir else {
            return Track(None);
        };
        if plan.scope != Scope::User || plan.target_scope != Scope::User {
            return Track(None);
        }
        let (kind, destination) = match &plan.request {
            Request::Copy { to, .. } => (journal::JobKind::Copy, Some(to.clone())),
            Request::Move { to, .. } => (journal::JobKind::Move, Some(to.clone())),
            Request::Trash { .. } => (journal::JobKind::Trash, None),
            _ => return Track(None),
        };
        let items = plan
            .steps
            .iter()
            .map(|step| {
                let mut item = journal::JobItem::new(
                    step.source.clone().unwrap_or_default(),
                    step.target.clone(),
                );
                let answer = step
                    .decision_key()
                    .and_then(|key| decisions.decision_for(&key));
                item.answer = match (step.conflict, answer) {
                    (None, _) => step.keep_both.then_some(journal::Answer::KeepBoth),
                    (Some(_), Some(Decision::KeepBoth)) => Some(journal::Answer::KeepBoth),
                    (Some(conflict), Some(Decision::Replace))
                        if conflict.allows(Decision::Replace) =>
                    {
                        Some(journal::Answer::Replace)
                    }
                    _ => None,
                };
                // An answer runs an item with a question, and nothing runs one
                // that was refused.
                let runs = match step.conflict {
                    None => true,
                    Some(conflict) => conflict.needs_decision() && item.answer.is_some(),
                };
                if !runs {
                    item.state = journal::ItemState::Skipped;
                }
                item
            })
            .collect();
        let journal = journal::Journal::new(dir, journal::JobRecord::new(kind, destination, items));
        log_event(&format!("journal: {}", journal.path().display()));
        Track(Some(journal))
    }

    /// Build an operations object with an injected trash backend. The same
    /// plans and executor run; only listing, revalidation, restore and delete
    /// go to the backend.
    pub fn with_trash_backend(trash: Box<dyn TrashBackend>) -> Self {
        Self {
            undo: VecDeque::new(),
            trash,
            archive_index: std::sync::Mutex::new(None),
            passwords: Arc::new(crate::archive::PasswordStore::new()),
            journal_dir: None,
        }
    }

    /// The UI process's unlocked passwords.
    pub fn passwords(&self) -> &Arc<crate::archive::PasswordStore> {
        &self.passwords
    }

    /// The password this job may use for `archive`. Automation never sees one.
    fn password_for(&self, archive: &Path, access: PasswordAccess) -> Option<Password> {
        match access {
            PasswordAccess::Window => self.passwords.get(archive),
            PasswordAccess::Automation => None,
        }
    }

    /// Keep the index a plan just read, with the file's size and time.
    fn remember_index(&self, path: &Path, index: &crate::archive::ArchiveIndex) {
        let Some((len, modified)) = archive_facts(path) else {
            return;
        };
        if let Ok(mut cached) = self.archive_index.lock() {
            *cached = Some(CachedIndex {
                path: path.to_path_buf(),
                len,
                modified,
                index: index.clone(),
            });
        }
    }

    /// The archive's index: the planned one while the file is unchanged,
    /// otherwise a fresh read.
    fn index_for(
        &self,
        path: &Path,
        options: &crate::archive::ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<crate::archive::ArchiveIndex, crate::archive::ArchiveError> {
        let facts = archive_facts(path);
        if let Ok(cached) = self.archive_index.lock()
            && let Some(cached) = cached.as_ref()
            && cached.path == path
            && Some((cached.len, cached.modified)) == facts
        {
            return Ok(cached.index.clone());
        }
        crate::archive::list(path, options, cancel)
    }

    /// List the trash through the operations' backend.
    pub fn list_trash(&self) -> Result<Vec<TrashItem>, TrashError> {
        self.trash.list()
    }

    /// How many records the undo stack holds.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Plan one request. Read-only: it never creates, trashes or moves
    /// anything. Undo plans look at the newest record. This is the window's
    /// view; use [`FileOperations::plan_with`] for agent or CLI work.
    pub fn plan(&self, request: &Request) -> Plan {
        self.plan_with(request, PasswordAccess::Window)
    }

    /// Plan one request, saying whether it may use a password the window
    /// unlocked. Automation never does.
    pub fn plan_with(&self, request: &Request, access: PasswordAccess) -> Plan {
        match request {
            Request::Trash { paths, scope } => plan_trash(paths, *scope),
            Request::Copy {
                paths,
                to,
                scope,
                target_scope,
                helper,
            } => plan_copy_or_move(paths, to, false, *scope, *target_scope, *helper),
            Request::Move {
                paths,
                to,
                scope,
                target_scope,
            } => plan_copy_or_move(paths, to, true, *scope, *target_scope, false),
            Request::Rename { path, name, scope } => plan_rename(path, name, *scope),
            Request::NewFolder {
                name,
                in_folder,
                scope,
            } => plan_new_folder(name, in_folder, *scope),
            Request::NewFile {
                name,
                in_folder,
                scope,
            } => plan_new_file(name, in_folder, *scope),
            Request::Compress {
                paths,
                name,
                kind,
                scope,
            } => plan_compress(paths, name, *kind, *scope),
            Request::Extract {
                archive,
                entries,
                to,
                wrap,
                scope,
            } => {
                let password = self.password_for(archive, access);
                plan_extract(
                    archive,
                    entries,
                    to,
                    wrap.clone(),
                    *scope,
                    password.as_ref(),
                    access,
                    &|index| self.remember_index(archive, index),
                )
            }
            Request::OpenArchiveEntry {
                archive,
                entry,
                app,
                chooser,
                scope,
            } => {
                let password = self.password_for(archive, access);
                plan_open_archive_entry(
                    archive,
                    entry,
                    app.clone(),
                    *chooser,
                    *scope,
                    password.as_ref(),
                    access,
                    &|index| self.remember_index(archive, index),
                )
            }
            Request::ExportArchiveEntries {
                archive,
                entries,
                scope,
            } => {
                let password = self.password_for(archive, access);
                plan_export_archive_entries(
                    archive,
                    entries,
                    *scope,
                    password.as_ref(),
                    access,
                    &|index| self.remember_index(archive, index),
                )
            }
            Request::DeletePermanent {
                paths,
                scope,
                helper,
            } => plan_delete_permanent(paths, *scope, *helper),
            Request::TakeOwnership { paths, scope } => plan_take_ownership(paths, *scope),
            Request::ResumeJob { journal } | Request::CleanUpJob { journal } => {
                plan_interrupted(request, journal)
            }
            Request::Restore { items } => plan_restore(self.trash.as_ref(), items),
            Request::EmptyTrash => plan_empty(self.trash.as_ref()),
            Request::DeleteSelected { items } => plan_selected(self.trash.as_ref(), items),
            Request::Undo => plan_undo(self.undo.back()),
        }
    }

    /// The dry-run lines for a request.
    pub fn dry_run(&self, request: &Request) -> Vec<String> {
        self.plan(request).lines()
    }

    /// Run a plan on the calling thread.
    ///
    /// Every conflict must already have a decision. A cancelled run stops
    /// before the next item, so whatever finished stays and the undo record
    /// holds exactly that. A failed item does not stop the others.
    pub fn execute<P: FnMut(Progress)>(
        &mut self,
        plan: &Plan,
        decisions: &Decisions,
        cancellable: &gio::Cancellable,
        progress: P,
    ) -> Result<Report, ExecuteError> {
        self.execute_with(
            plan,
            decisions,
            cancellable,
            progress,
            PasswordAccess::Window,
        )
    }

    /// Run a plan with the password policy the caller was admitted under. The
    /// worker uses `Automation` for an agent or CLI job, so it never reads a
    /// stored password even while the window has the archive unlocked.
    pub fn execute_with<P: FnMut(Progress)>(
        &mut self,
        plan: &Plan,
        decisions: &Decisions,
        cancellable: &gio::Cancellable,
        mut progress: P,
        access: PasswordAccess,
    ) -> Result<Report, ExecuteError> {
        if decisions.is_cancelled() {
            return Ok(Report {
                cancelled: true,
                items: plan.steps.iter().map(cancelled_result).collect(),
                ..Report::default()
            });
        }

        if plan.request.needs_permanent_confirmation() {
            return Err(ExecuteError::ConfirmationRequired);
        }

        let unanswered: Vec<ItemKey> = plan
            .decisions()
            .filter(|step| {
                step.decision_key()
                    .is_none_or(|key| decisions.decision_for(&key).is_none())
            })
            .filter_map(Step::decision_key)
            .collect();
        if !unanswered.is_empty() {
            return Err(ExecuteError::UnansweredConflicts(unanswered));
        }

        if let Request::ResumeJob { journal } = &plan.request {
            return Ok(self.execute_resume(journal, plan, cancellable, progress));
        }
        if let Request::CleanUpJob { journal } = &plan.request {
            return Ok(execute_clean_up(journal, plan));
        }

        if plan.request == Request::Undo {
            if plan.undo.is_none() {
                return Err(ExecuteError::NothingToUndo);
            }
            return Ok(self.execute_undo(plan, cancellable, progress));
        }

        if matches!(plan.request, Request::OpenArchiveEntry { .. }) {
            return Ok(self.execute_open_archive_entry(plan, cancellable, progress, access));
        }

        if matches!(plan.request, Request::ExportArchiveEntries { .. }) {
            return Ok(self.execute_export_archive_entries(plan, cancellable, progress, access));
        }

        log_event(&format!("starting {}", plan.request.summary()));

        // P2bt: one administrator helper (one password prompt) for every
        // step of this job that needs it, started at the first such step and
        // ended when the job ends.
        let mut admin_session: Option<admin_helper::Session> = None;
        let copy_helper = matches!(plan.request(), Request::Copy { helper: true, .. });
        // The helper reads what the user can't and reports its own total;
        // sizing the sources as the user first would count them short.
        let sizes = match copy_helper {
            true => Vec::new(),
            false => plan_sizes(plan, decisions),
        };
        let mut reporter = Reporter {
            progress: &mut progress,
            items_total: plan.steps.len(),
            items_done: 0,
            bytes_done: 0,
            bytes_total: total_bytes(&sizes),
            no_space: false,
            counted: None,
            partial_note: None,
        };
        let mut report = Report::default();
        let mut builder = RecordBuilder::default();

        if cancellable.is_cancelled() {
            report.cancelled = true;
            report.items.extend(plan.steps.iter().map(cancelled_result));
            return Ok(report);
        }

        // Names already claimed by items this run has reached. A planned
        // KeepBoth name is used when it is still free; otherwise the base
        // name is reused to find the next free one.
        let mut claimed: HashSet<PathBuf> = HashSet::new();
        let mut track = self.start_journal(plan, decisions);
        reporter.partial_note = track.0.as_ref().map(journal::Journal::partial_note);
        let mut batch = Batch::default();
        // Names in the Trash reserved ahead, by step.
        let mut reserved = BTreeMap::new();

        for (index, step) in plan.steps.iter().enumerate() {
            let next = sizes.get(index).copied().unwrap_or_default();
            batch.settle_if_due(next, &mut track, &mut report, &mut builder);
            if cancellable.is_cancelled() {
                report.cancelled = true;
                report.items.push(cancelled_result(step));
                continue;
            }

            if step.action == Action::Trash {
                if let Some(conflict @ Conflict::NoRoomInTrash) = step.conflict {
                    report.items.push(result(
                        step,
                        None,
                        ItemOutcome::Refused(conflict.text().to_string()),
                    ));
                    reporter.item_finished();
                    continue;
                }
                let Some(source) = step.source.clone() else {
                    report
                        .items
                        .push(failed_result(step, "the plan has no source"));
                    reporter.item_finished();
                    continue;
                };
                if home_trash::route(&source, plan.scope) == home_trash::Route::Home {
                    let at = SystemTime::now();
                    let copied = track
                        .reserve(index, &source, &mut reserved)
                        .map_err(CopyStop::failed)
                        .and_then(|name| {
                            name.copy(&source, &mut reporter, Some(cancellable), false)
                                .map(|copied| (name, copied))
                        });
                    match copied {
                        Ok((name, home_trash::Copied::Renamed)) => {
                            track.mark(index, journal::ItemState::Done);
                            builder
                                .trashed
                                .push(Trashed::at_entry(&source, &name.entry, at));
                            report.items.push(done_result(step, None));
                        }
                        Ok((name, home_trash::Copied::Staged)) => {
                            report.items.push(done_result(step, None));
                            let entry = name.entry.clone();
                            let rest = Rest::Trash {
                                reserved: name,
                                placed: false,
                                fresh: true,
                                at,
                            };
                            batch.add(index, &report, &source, &entry, rest);
                        }
                        Err(stop) => {
                            if !stop.cancelled {
                                track.mark(index, journal::ItemState::Failed);
                            }
                            report.cancelled |= stop.cancelled;
                            report.items.push(match stop.cancelled {
                                true => cancelled_result(step),
                                false => failed_result(step, &stop.why),
                            });
                        }
                    }
                } else {
                    // A rename on the main drive, which needs no journal.
                    match trash_and_record(&source, plan.scope, &mut reporter, Some(cancellable)) {
                        Ok(trashed) => {
                            track.mark(index, journal::ItemState::Done);
                            builder.trashed.push(trashed);
                            report.items.push(done_result(step, None));
                        }
                        Err(stop) => {
                            track.mark(index, journal::ItemState::Failed);
                            report.items.push(failed_result(step, &stop.why));
                        }
                    }
                }
                reporter.item_finished();
                log_event(
                    &report
                        .items
                        .last()
                        .map(ItemResult::line)
                        .unwrap_or_default(),
                );
                continue;
            }

            if step.action == Action::Restore {
                let Some(identity) = step.trash.clone() else {
                    report
                        .items
                        .push(failed_result(step, "the plan has no trash item"));
                    reporter.item_finished();
                    continue;
                };
                let Some(mut target) = step.target.clone() else {
                    report
                        .items
                        .push(failed_result(step, "the plan has no original path"));
                    reporter.item_finished();
                    continue;
                };
                let original = target.clone();

                let mut decision = None;
                if let Some(conflict) = step.conflict {
                    if conflict.needs_decision() {
                        let key = step
                            .decision_key()
                            .unwrap_or_else(|| ItemKey::Trash(identity.uri().clone()));
                        decision = decisions.decision_for(&key);
                        match decision {
                            Some(Decision::Skip) => {
                                report.items.push(result(step, None, ItemOutcome::Skipped));
                                reporter.item_finished();
                                continue;
                            }
                            Some(Decision::Cancel) | None => {
                                report.cancelled = true;
                                report.items.push(cancelled_result(step));
                                continue;
                            }
                            Some(Decision::KeepBoth) => {
                                // Whether the item is a folder isn't known
                                // here: what has its name most likely is one
                                // too.
                                let is_folder = path_facts(&target, plan.target_scope).is_dir;
                                match free_copy_name(
                                    &target,
                                    &claimed,
                                    plan.target_scope,
                                    is_folder,
                                ) {
                                    Ok(free) => target = free,
                                    Err(error) => {
                                        report.items.push(failed_result(step, &error));
                                        reporter.item_finished();
                                        continue;
                                    }
                                }
                            }
                            Some(Decision::Replace) => {}
                        }
                    } else {
                        report.items.push(result(
                            step,
                            None,
                            ItemOutcome::Refused(conflict.text().to_string()),
                        ));
                        reporter.item_finished();
                        continue;
                    }
                }
                let again = !claimed.insert(target.clone());

                // Revalidate the exact identity after the human made any
                // target decision. A changed item is refused, never deleted or
                // written over.
                match self.trash.revalidate(&identity) {
                    Ok(fresh) if fresh.original() == Some(original.as_path()) => {}
                    Ok(_) => {
                        report.items.push(result(
                            step,
                            None,
                            ItemOutcome::Refused(Conflict::Changed.text().to_string()),
                        ));
                        reporter.item_finished();
                        continue;
                    }
                    Err(error) => {
                        let outcome = match error {
                            TrashError::Missing
                            | TrashError::Changed
                            | TrashError::Unverifiable => ItemOutcome::Refused(error.to_string()),
                            _ => ItemOutcome::Failed(error.to_string()),
                        };
                        report.items.push(result(step, None, outcome));
                        reporter.item_finished();
                        continue;
                    }
                }

                let Some(parent) = target.parent() else {
                    report.items.push(result(
                        step,
                        None,
                        ItemOutcome::Refused(Conflict::MissingParent.text().to_string()),
                    ));
                    reporter.item_finished();
                    continue;
                };
                if !is_folder(parent, plan.target_scope) {
                    report.items.push(result(
                        step,
                        None,
                        ItemOutcome::Refused(Conflict::MissingParent.text().to_string()),
                    ));
                    reporter.item_finished();
                    continue;
                }
                if !parent_is_writable(parent, plan.target_scope) {
                    report.items.push(result(
                        step,
                        None,
                        ItemOutcome::Refused(Conflict::ParentNotWritable.text().to_string()),
                    ));
                    reporter.item_finished();
                    continue;
                }

                if decision == Some(Decision::Replace) && path_exists(&target, plan.target_scope) {
                    let Some(trashed) = make_way(
                        step,
                        &target,
                        plan.target_scope,
                        &mut reporter,
                        cancellable,
                        &mut report,
                    ) else {
                        continue;
                    };
                    builder.replace(trashed, again);
                }

                // GVfs restores by a move with no fallback, which fails when
                // the original location is on another drive than the trash
                // entry (P2bm: everything is trashed to the main drive). Copy
                // it back and check it there.
                let across = self.trash.local_path(&identity).filter(|local| {
                    fs::symlink_metadata(local).ok().map(|m| m.dev())
                        != home_trash::device_near(&target)
                });
                let restored = match across {
                    Some(local) => restore_files(&local, &target, &mut reporter, Some(cancellable)),
                    None => self
                        .trash
                        .restore(&identity, &target, cancellable)
                        .map_err(CopyStop::failed),
                };
                match restored {
                    Ok(()) => {
                        match fs::symlink_metadata(&target) {
                            Ok(metadata) => builder.restored.push(Restored {
                                path: target.clone(),
                                dev: metadata.dev(),
                                ino: metadata.ino(),
                            }),
                            Err(error) => {
                                report.items.push(result(
                                    step,
                                    Some(target.clone()),
                                    ItemOutcome::Failed(format!(
                                        "restored but its new identity could not be read: {error}"
                                    )),
                                ));
                                reporter.item_finished();
                                continue;
                            }
                        }
                        report.items.push(done_result(step, Some(target)));
                    }
                    Err(stop) if stop.cancelled => {
                        report.cancelled = true;
                        report.items.push(cancelled_result(step));
                    }
                    Err(stop) => {
                        let outcome = ItemOutcome::Failed(stop.why);
                        report.items.push(result(step, Some(target), outcome));
                    }
                }
                reporter.item_finished();
                log_event(
                    &report
                        .items
                        .last()
                        .map(ItemResult::line)
                        .unwrap_or_default(),
                );
                continue;
            }

            if step.action == Action::Compress {
                if let Some(conflict) = step.conflict {
                    report.items.push(result(
                        step,
                        step.target.clone(),
                        ItemOutcome::Refused(conflict.text().to_string()),
                    ));
                    reporter.item_finished();
                    continue;
                }
                let Some(target) = step.target.clone() else {
                    report
                        .items
                        .push(failed_result(step, "the plan has no destination"));
                    reporter.item_finished();
                    continue;
                };
                let (paths, kind) = match &plan.request {
                    Request::Compress { paths, kind, .. } => (paths.clone(), *kind),
                    _ => {
                        report
                            .items
                            .push(failed_result(step, "this is not a compress plan"));
                        reporter.item_finished();
                        continue;
                    }
                };
                let parent = target.parent().unwrap_or_else(|| Path::new("/"));
                let cancel = || cancellable.is_cancelled();
                let created = {
                    let mut archive_progress = |update: crate::archive::Progress| {
                        reporter.items_done = update.entries_done;
                        reporter.items_total = update.entries_total;
                        reporter.bytes_done = update.bytes_done;
                        reporter.bytes_total = update.bytes_total;
                        reporter.report();
                    };
                    crate::archive::create(
                        kind,
                        &paths,
                        parent,
                        &target,
                        CreateOptions {
                            level: CompressionLevel::Default,
                        },
                        &cancel,
                        &mut archive_progress,
                    )
                };

                match created {
                    Ok(created) => {
                        for skipped in &created.skipped {
                            report.items.push(ItemResult {
                                action: Action::Compress,
                                source: skipped.path.clone(),
                                target: None,
                                trash: None,
                                outcome: ItemOutcome::SkippedWith(skipped.reason.clone()),
                            });
                        }
                        let metadata = fs::metadata(&created.path).ok();
                        builder.archive = Some(CompressedArchive {
                            path: created.path.clone(),
                            size: metadata
                                .as_ref()
                                .map(|metadata| metadata.len())
                                .unwrap_or(0),
                            modified: metadata.and_then(|metadata| metadata.modified().ok()),
                        });
                        reporter.items_done = reporter.items_total;
                        reporter.bytes_done = reporter.bytes_total.unwrap_or(created.bytes);
                        reporter.report();
                        report.items.push(done_result(step, Some(created.path)));
                    }
                    Err(crate::archive::ArchiveError::Cancelled) => {
                        report.cancelled = true;
                        report
                            .items
                            .push(result(step, Some(target), ItemOutcome::Cancelled));
                        reporter.item_finished();
                    }
                    Err(error) => {
                        report.items.push(result(
                            step,
                            Some(target),
                            ItemOutcome::Failed(error.to_string()),
                        ));
                        reporter.item_finished();
                    }
                }
                log_event(
                    &report
                        .items
                        .last()
                        .map(ItemResult::line)
                        .unwrap_or_default(),
                );
                continue;
            }

            if step.action == Action::Extract {
                if let Some(conflict) = step.conflict
                    && !conflict.needs_decision()
                {
                    report.items.push(result(
                        step,
                        step.target.clone(),
                        ItemOutcome::Refused(conflict.text().to_string()),
                    ));
                    reporter.item_finished();
                    continue;
                }
                let Some(target) = step.target.clone() else {
                    report
                        .items
                        .push(failed_result(step, "the plan has no destination"));
                    reporter.item_finished();
                    continue;
                };
                let (archive, entries, wrap) = match &plan.request {
                    Request::Extract {
                        archive,
                        entries,
                        wrap,
                        ..
                    } => (archive.clone(), entries.clone(), wrap.clone()),
                    _ => {
                        report
                            .items
                            .push(failed_result(step, "this is not an extract plan"));
                        reporter.item_finished();
                        continue;
                    }
                };

                let mut decision = None;
                if let Some(conflict) = step.conflict {
                    let key = step
                        .decision_key()
                        .unwrap_or_else(|| ItemKey::Path(target.clone()));
                    decision = decisions.decision_for(&key);
                    match decision {
                        Some(decision) if !conflict.allows(decision) => {
                            report.items.push(result(
                                step,
                                None,
                                ItemOutcome::Refused(conflict.text().to_string()),
                            ));
                            reporter.item_finished();
                            continue;
                        }
                        Some(Decision::Skip) => {
                            report.items.push(result(step, None, ItemOutcome::Skipped));
                            reporter.item_finished();
                            continue;
                        }
                        Some(Decision::Cancel) | None => {
                            report.cancelled = true;
                            report.items.push(cancelled_result(step));
                            continue;
                        }
                        Some(Decision::KeepBoth | Decision::Replace) => {}
                    }
                }

                let mut final_target = target.clone();
                if decision == Some(Decision::KeepBoth) {
                    // As for a restore.
                    let is_folder = path_facts(&target, plan.target_scope).is_dir;
                    match free_copy_name(&target, &claimed, plan.target_scope, is_folder) {
                        Ok(free) => final_target = free,
                        Err(error) => {
                            report.items.push(failed_result(step, &error));
                            reporter.item_finished();
                            continue;
                        }
                    }
                }
                let again = !claimed.insert(final_target.clone());

                // Before a Replace trashes anything.
                if !path_exists(&archive, plan.scope) {
                    report
                        .items
                        .push(failed_result(step, "the archive is gone"));
                    reporter.item_finished();
                    continue;
                }
                if decision == Some(Decision::Replace)
                    && path_exists(&final_target, plan.target_scope)
                {
                    let Some(trashed) = make_way(
                        step,
                        &final_target,
                        plan.target_scope,
                        &mut reporter,
                        cancellable,
                        &mut report,
                    ) else {
                        continue;
                    };
                    builder.replace(trashed, again);
                }

                // A whole archive with a wrap folder is one call: it keeps
                // A1's own partial progress and cancel behaviour. Every other
                // step lands one top-level entry at its own name.
                let cancel = || cancellable.is_cancelled();
                let mut archive_progress = |update: crate::archive::Progress| {
                    reporter.items_done = update.entries_done;
                    reporter.items_total = update.entries_total;
                    reporter.bytes_done = update.bytes_done;
                    reporter.bytes_total = update.bytes_total;
                    reporter.report();
                };
                let step_inner = inner_of_step(step, &archive);
                let limits = crate::archive::ArchiveLimits::default();
                let password = self.password_for(&archive, access);
                let options = password.as_ref().map_or_else(
                    || crate::archive::ReadOptions::new(limits),
                    |password| crate::archive::ReadOptions::with_password(limits, password),
                );
                let extraction = self
                    .index_for(&archive, &options, &cancel)
                    .and_then(|index| {
                        if wrap.is_some() && entries.is_empty() {
                            crate::archive::extract_from_index(
                                &archive,
                                &index,
                                &[],
                                &final_target,
                                crate::archive::ConflictPolicy::Skip,
                                &options,
                                &cancel,
                                &mut archive_progress,
                            )
                        } else {
                            crate::archive::extract_one_from_index(
                                &archive,
                                &index,
                                &step_inner,
                                &final_target,
                                crate::archive::ConflictPolicy::Skip,
                                &options,
                                &cancel,
                                &mut archive_progress,
                            )
                        }
                    });

                match extraction {
                    Ok(extracted) => {
                        let mut landed = false;
                        for item in &extracted.items {
                            match &item.outcome {
                                crate::archive::Outcome::Extracted(_) => landed = true,
                                crate::archive::Outcome::Skipped(reason) => {
                                    if Path::new(&item.entry) != step_inner.as_path() {
                                        report.items.push(ItemResult {
                                            action: Action::Extract,
                                            source: archive.join(&item.entry),
                                            target: None,
                                            trash: None,
                                            outcome: ItemOutcome::SkippedWith(
                                                skip_reason_text(*reason).to_string(),
                                            ),
                                        });
                                    }
                                }
                                crate::archive::Outcome::Refused(error) => {
                                    if let Some(need) = error.password_problem() {
                                        report.password_need = Some(need);
                                    }
                                    if Path::new(&item.entry) != step_inner.as_path() {
                                        report.items.push(ItemResult {
                                            action: Action::Extract,
                                            source: archive.join(&item.entry),
                                            target: None,
                                            trash: None,
                                            outcome: ItemOutcome::Refused(error.to_string()),
                                        });
                                    }
                                }
                            }
                        }
                        if landed {
                            builder.copies.push(final_target.clone());
                            report.items.push(done_result(step, Some(final_target)));
                        } else if extracted.refused() > 0 {
                            let refusal =
                                extracted.items.iter().find_map(|item| match &item.outcome {
                                    crate::archive::Outcome::Refused(error) => Some(error),
                                    _ => None,
                                });
                            if let Some(need) = refusal.and_then(|error| error.password_problem()) {
                                report.password_need = Some(need);
                            }
                            let reason = refusal
                                .map(|error| error.to_string())
                                .unwrap_or_else(|| "the entry was refused".to_string());
                            report.items.push(result(
                                step,
                                Some(final_target),
                                ItemOutcome::Refused(reason),
                            ));
                        } else {
                            report.items.push(result(
                                step,
                                Some(final_target),
                                ItemOutcome::Skipped,
                            ));
                        }
                    }
                    Err(crate::archive::ArchiveError::Cancelled) => {
                        // A1 keeps the entries it finished before the cancel;
                        // the whole archive's wrap folder is one created
                        // target, so undo can trash it.
                        if path_exists(&final_target, plan.target_scope) {
                            builder.copies.push(final_target.clone());
                        }
                        report.cancelled = true;
                        report
                            .items
                            .push(result(step, Some(final_target), ItemOutcome::Cancelled));
                    }
                    Err(error) => {
                        if let Some(need) = error.password_problem() {
                            report.password_need = Some(need);
                        }
                        if path_exists(&final_target, plan.target_scope) {
                            builder.copies.push(final_target.clone());
                        }
                        report.items.push(result(
                            step,
                            Some(final_target),
                            ItemOutcome::Failed(error.to_string()),
                        ));
                    }
                }
                // A1 drives the entry count and byte bar inside one step; do
                // not add a second item for the step itself.
                reporter.items_done = reporter.items_total;
                reporter.report();
                log_event(
                    &report
                        .items
                        .last()
                        .map(ItemResult::line)
                        .unwrap_or_default(),
                );
                continue;
            }

            let Some(source) = step.source.clone() else {
                report
                    .items
                    .push(failed_result(step, "the plan has no source"));
                reporter.item_finished();
                continue;
            };

            if step.action == Action::PermanentDelete {
                // The user's own items (P2bm's no-room choice) may be whole
                // folders: removed as a tree, never following a link. An
                // administrator tab keeps GVfs's delete.
                let deleted = match plan.scope {
                    // P2bt: on half the cores, with the bar counting entries.
                    Scope::User => delete_tree_reporting(&source, &mut reporter, cancellable),
                    // P2bt: Delete as Administrator runs one pkexec helper for
                    // the whole tree, one password prompt (P2bs went through
                    // `admin://` entry by entry). An administrator tab's own
                    // Delete keeps that GVfs route.
                    Scope::Admin
                        if matches!(
                            plan.request(),
                            Request::DeletePermanent { helper: true, .. }
                        ) =>
                    {
                        admin_helper::run_order(
                            &mut admin_session,
                            &admin_helper::Order::Delete(source.clone()),
                            &mut reporter,
                            cancellable,
                        )
                    }
                    Scope::Admin => {
                        delete_tree_via(&source, Scope::Admin, &mut reporter, cancellable)
                    }
                };
                match deleted {
                    Ok(()) => report.items.push(done_result(step, None)),
                    Err(error) if error == "cancelled" => {
                        report.cancelled = true;
                        report.items.push(cancelled_result(step));
                    }
                    Err(error) => report.items.push(failed_result(
                        step,
                        &format!("could not delete it: {error}"),
                    )),
                }
                reporter.item_finished();
                log_event(
                    &report
                        .items
                        .last()
                        .map(ItemResult::line)
                        .unwrap_or_default(),
                );
                continue;
            }

            if step.action == Action::TakeOwnership {
                let taken = match plan.scope {
                    Scope::User => access::add_owner_bits(&source).map(|_| ()),
                    // P2bt: Make Mine through the administrator helper, one
                    // password prompt, on half the cores.
                    Scope::Admin => admin_helper::run_order(
                        &mut admin_session,
                        &admin_helper::Order::Own(source.clone()),
                        &mut reporter,
                        cancellable,
                    ),
                };
                match taken {
                    Ok(()) => report.items.push(done_result(step, None)),
                    Err(error) if error == "cancelled" => {
                        report.cancelled = true;
                        report.items.push(cancelled_result(step));
                    }
                    Err(error) => report.items.push(failed_result(step, &error)),
                }
                reporter.item_finished();
                log_event(
                    &report
                        .items
                        .last()
                        .map(ItemResult::line)
                        .unwrap_or_default(),
                );
                continue;
            }

            let mut decision = None;
            if let Some(conflict) = step.conflict {
                if conflict.needs_decision() {
                    let key = step
                        .decision_key()
                        .unwrap_or_else(|| ItemKey::Path(source.clone()));
                    decision = decisions.decision_for(&key);
                    match decision {
                        Some(decision) if !conflict.allows(decision) => {
                            report.items.push(result(
                                step,
                                None,
                                ItemOutcome::Refused(conflict.text().to_string()),
                            ));
                            reporter.item_finished();
                            continue;
                        }
                        Some(Decision::Skip) => {
                            report.items.push(result(step, None, ItemOutcome::Skipped));
                            reporter.item_finished();
                            continue;
                        }
                        Some(Decision::Cancel) | None => {
                            report.cancelled = true;
                            report.items.push(cancelled_result(step));
                            continue;
                        }
                        Some(Decision::KeepBoth | Decision::Replace) => {}
                    }
                } else {
                    report.items.push(result(
                        step,
                        None,
                        ItemOutcome::Refused(conflict.text().to_string()),
                    ));
                    reporter.item_finished();
                    continue;
                }
            }

            let Some(mut target) = step.target.clone() else {
                report
                    .items
                    .push(failed_result(step, "the plan has no target"));
                reporter.item_finished();
                continue;
            };

            let is_folder = || {
                let scope = if copy_helper { Scope::User } else { plan.scope };
                path_facts(&source, scope).is_dir
            };
            if step.keep_both {
                let planned_is_free =
                    !path_exists(&target, plan.target_scope) && !claimed.contains(&target);
                if !planned_is_free {
                    let parent = target.parent().unwrap_or_else(|| Path::new("/"));
                    let base = source
                        .file_name()
                        .map(|name| parent.join(name))
                        .unwrap_or_else(|| target.clone());
                    match free_copy_name(&base, &claimed, plan.target_scope, is_folder()) {
                        Ok(free) => target = free,
                        Err(error) => {
                            report.items.push(failed_result(step, &error));
                            reporter.item_finished();
                            continue;
                        }
                    }
                }
            } else if decision == Some(Decision::KeepBoth) {
                match free_copy_name(&target, &claimed, plan.target_scope, is_folder()) {
                    Ok(free) => target = free,
                    Err(error) => {
                        report.items.push(failed_result(step, &error));
                        reporter.item_finished();
                        continue;
                    }
                }
            }
            let again = !claimed.insert(target.clone());

            if step.action == Action::NewFile {
                match create_empty_file(&target, plan.target_scope) {
                    Ok(()) => {
                        report.items.push(done_result(step, Some(target)));
                    }
                    Err(CreateFileError::Exists) => report.items.push(result(
                        step,
                        Some(target),
                        ItemOutcome::Refused(Conflict::NameTaken.text().to_string()),
                    )),
                    Err(CreateFileError::Create(error)) => report.items.push(result(
                        step,
                        Some(target),
                        ItemOutcome::Failed(format!("could not create it: {error}")),
                    )),
                    Err(CreateFileError::Close(error)) => report.items.push(result(
                        step,
                        Some(target),
                        ItemOutcome::Failed(format!(
                            "created the file but could not close it; the file may already exist and was left alone: {error}"
                        )),
                    )),
                }
                reporter.item_finished();
                log_event(
                    &report
                        .items
                        .last()
                        .map(ItemResult::line)
                        .unwrap_or_default(),
                );
                continue;
            }

            // Before a Replace trashes anything.
            let source_scope = if copy_helper { Scope::User } else { plan.scope };
            if !path_exists(&source, source_scope) {
                report.items.push(failed_result(step, "the source is gone"));
                reporter.item_finished();
                continue;
            }

            if decision == Some(Decision::Replace) && path_exists(&target, plan.target_scope) {
                batch.settle_before_replacing(&target, &mut track, &mut report, &mut builder);
                let Some(trashed) = make_way(
                    step,
                    &target,
                    plan.target_scope,
                    &mut reporter,
                    cancellable,
                    &mut report,
                ) else {
                    continue;
                };
                builder.replace(trashed, again);
            }

            if step.action == Action::Copy {
                track.begin(index, &target);
            }
            // A cancel that stopped this item, rather than a failure.
            let mut stopped = false;
            // What is left to do once the copy is on disk.
            let mut rest = None;
            let outcome = match step.action {
                // P2bt: Copy as Administrator through the helper; the copies
                // are already the user's, owner bits added.
                Action::Copy if copy_helper => admin_helper::run_order(
                    &mut admin_session,
                    &admin_helper::Order::Copy(source.clone(), target.clone()),
                    &mut reporter,
                    cancellable,
                )
                .map(|()| rest = Some(Rest::Copy))
                .inspect_err(|error| stopped = error == "cancelled"),
                Action::Copy => copy_tree(
                    &source,
                    &target,
                    &mut reporter,
                    plan.scope,
                    plan.target_scope,
                    Some(cancellable),
                )
                .map_err(|stop| {
                    // What arrived stays, and an undo puts it in the Trash.
                    if stop.arrived {
                        builder.copies.push(target.clone());
                    }
                    stopped = stop.cancelled;
                    stop.copied_line()
                })
                .and_then(|()| {
                    // P2bs: Copy as Administrator. The copies are the user's
                    // (written by the user); owner read/write makes sure the
                    // user can open them. The originals are untouched.
                    rest = Some(Rest::Copy);
                    if plan.scope == Scope::Admin && plan.target_scope == Scope::User {
                        access::add_owner_bits(&target).map(|_| ())
                    } else {
                        Ok(())
                    }
                }),
                Action::Move if plan.scope == Scope::User => move_or_copy(
                    &source,
                    &target,
                    &mut reporter,
                    plan.target_scope,
                    cancellable,
                    &mut || track.begin(index, &target),
                )
                .map(|moved| match moved {
                    Moved::Renamed => {
                        builder.move_pairs.push((source.clone(), target.clone()));
                    }
                    Moved::Copied => rest = Some(Rest::Move),
                })
                .map_err(|stop| {
                    if stop.arrived {
                        builder.arrived.push(target.clone());
                    }
                    stopped = stop.cancelled;
                    stop.why
                }),
                Action::Move => move_item(
                    &source,
                    &target,
                    &mut reporter,
                    plan.scope,
                    plan.target_scope,
                    cancellable,
                )
                .map(|()| {
                    builder.move_pairs.push((source.clone(), target.clone()));
                })
                .map_err(|stop| {
                    if stop.arrived {
                        builder.arrived.push(target.clone());
                    }
                    stopped = stop.cancelled;
                    stop.why
                }),
                Action::Rename => {
                    rename_item(&source, &target, plan.scope, plan.target_scope).map(|()| {
                        builder.rename = Some((source.clone(), target.clone()));
                    })
                }
                Action::NewFolder => make_folder(&target, plan.target_scope).map(|()| {
                    builder.new_folder = Some(target.clone());
                }),
                Action::Trash
                | Action::Compress
                | Action::Extract
                | Action::Open
                | Action::Export
                | Action::Restore
                | Action::Empty
                | Action::DeleteSelected
                | Action::NewFile
                | Action::PermanentDelete
                | Action::TakeOwnership => {
                    Err("the plan has a step that cannot run here".to_string())
                }
            };

            if matches!(step.action, Action::Copy | Action::Move) && reporter.no_space {
                report.no_space = Some(target.clone());
            }
            let state = match &outcome {
                Ok(()) => journal::ItemState::Done,
                Err(_) => journal::ItemState::Failed,
            };
            match outcome {
                Ok(()) => {
                    report.items.push(done_result(step, Some(target.clone())));
                    match rest {
                        // root's own copies aren't waited for, as before.
                        Some(Rest::Copy) if plan.target_scope == Scope::Admin => {
                            builder.copies.push(target);
                        }
                        // P2bn: on disk before it's recorded as done, and
                        // before any original goes.
                        Some(rest) => batch.add(index, &report, &source, &target, rest),
                        None => track.mark(index, state),
                    }
                }
                Err(_) if stopped => {
                    report.cancelled = true;
                    report
                        .items
                        .push(result(step, Some(target), ItemOutcome::Cancelled));
                }
                Err(error) => {
                    track.mark(index, state);
                    report
                        .items
                        .push(result(step, Some(target), ItemOutcome::Failed(error)))
                }
            }

            reporter.item_finished();
            log_event(
                &report
                    .items
                    .last()
                    .map(ItemResult::line)
                    .unwrap_or_default(),
            );
        }

        batch.settle(&mut track, &mut report, &mut builder);
        reserved.values().for_each(home_trash::Reserved::release);

        if matches!(plan.request, Request::Restore { .. }) {
            let restored: Vec<TrashIdentity> = report
                .items
                .iter()
                .filter(|item| item.outcome == ItemOutcome::Done)
                .filter_map(|item| item.trash.clone())
                .collect();
            self.invalidate_trash_entries(&restored);
        }

        if let Some(record) = builder.into_record(&plan.request, plan.scope, plan.target_scope) {
            self.push_undo(record);
        }

        // The job ended in this process, finished, failed or cancelled:
        // nothing is left to resume, unless the app is closing.
        track.finish(report.cancelled);
        log_event(&format!("finished {}", plan.request.summary()));
        Ok(report)
    }

    /// Permanently delete exactly the entries in a confirmed, immutable empty
    /// plan. `execute` cannot reach this path; only the worker calls it after
    /// the destructive dialog's response. Each identity is revalidated first,
    /// and the plan's snapshot is the only deletion set.
    pub fn execute_empty<P: FnMut(Progress)>(
        &mut self,
        plan: &Plan,
        confirmation: EmptyConfirmation,
        cancellable: &gio::Cancellable,
        progress: P,
    ) -> Result<Report, ExecuteError> {
        if plan.request != Request::EmptyTrash {
            return Err(ExecuteError::NotAnEmptyPlan);
        }
        if !confirmation.matches(plan) {
            return Err(ExecuteError::ConfirmationMismatch);
        }
        self.execute_permanent(plan, "confirmed empty trash", cancellable, progress)
    }

    /// Permanently delete exactly the selected, confirmed plan. It shares the
    /// checked backend loop with Empty Trash but keeps a separate request,
    /// confirmation and wording. It never lists or scans the Trash, so a stale
    /// item cannot expand into an empty-everything fallback.
    pub fn execute_selected<P: FnMut(Progress)>(
        &mut self,
        plan: &Plan,
        confirmation: SelectedConfirmation,
        cancellable: &gio::Cancellable,
        progress: P,
    ) -> Result<Report, ExecuteError> {
        if !matches!(plan.request, Request::DeleteSelected { .. }) {
            return Err(ExecuteError::NotASelectedPlan);
        }
        if !confirmation.matches(plan) {
            return Err(ExecuteError::ConfirmationMismatch);
        }
        self.execute_permanent(
            plan,
            "confirmed selected permanent deletion",
            cancellable,
            progress,
        )
    }

    fn execute_permanent<P: FnMut(Progress)>(
        &mut self,
        plan: &Plan,
        label: &str,
        cancellable: &gio::Cancellable,
        mut progress: P,
    ) -> Result<Report, ExecuteError> {
        log_event(&format!("starting {label}"));
        let mut reporter = Reporter {
            progress: &mut progress,
            items_total: plan.steps.len(),
            items_done: 0,
            bytes_done: 0,
            bytes_total: None,
            no_space: false,
            counted: None,
            partial_note: None,
        };
        let mut report = Report::default();
        let mut deleted = Vec::new();

        for step in &plan.steps {
            if cancellable.is_cancelled() {
                report.cancelled = true;
                report.items.push(cancelled_result(step));
                continue;
            }

            let Some(identity) = step.trash.clone() else {
                report
                    .items
                    .push(failed_result(step, "the plan has no trash item"));
                reporter.item_finished();
                continue;
            };

            // Every confirmed item still goes through the checked backend.
            // That operation re-queries immediately before GIO deletion, so a
            // change after planning is refused there as well.
            match self.trash.delete_checked(&identity, cancellable) {
                Ok(()) => {
                    deleted.push(identity.clone());
                    report.items.push(done_result(step, None));
                }
                Err(error) => {
                    let outcome = match error {
                        // The item is already gone: report it as skipped so
                        // the remaining confirmed items still run.
                        TrashError::Missing => ItemOutcome::Skipped,
                        TrashError::Cancelled => {
                            report.cancelled = true;
                            ItemOutcome::Cancelled
                        }
                        TrashError::Changed | TrashError::Unverifiable => {
                            ItemOutcome::Refused(error.to_string())
                        }
                        TrashError::Unavailable(_) | TrashError::Io(_) => {
                            ItemOutcome::Failed(error.to_string())
                        }
                    };
                    report.items.push(result(step, None, outcome));
                }
            }

            reporter.item_finished();
            log_event(
                &report
                    .items
                    .last()
                    .map(ItemResult::line)
                    .unwrap_or_default(),
            );
        }

        self.invalidate_trash_entries(&deleted);
        log_event(&format!("finished {label}"));
        Ok(report)
    }

    /// Remove undo entries for trash identities that no longer exist, so a
    /// later item with the same name is never mistaken for the old one.
    fn invalidate_trash_entries(&mut self, identities: &[TrashIdentity]) {
        if identities.is_empty() {
            return;
        }
        for record in &mut self.undo {
            record.kind.retain_live(identities);
        }
        self.undo.retain(|record| !record.kind.is_empty());
    }

    fn push_undo(&mut self, record: UndoRecord) {
        if self.undo.len() == MAX_UNDO {
            self.undo.pop_front();
        }
        self.undo.push_back(record);
    }

    /// Continue a stopped job from its journal (P2bn). Finished items are
    /// left out; a file stopped part way continues when its original hasn't
    /// changed since; a move or delete whose copy was complete finishes its checked
    /// removal. The journal is updated as before and removed at the end.
    fn execute_resume<P: FnMut(Progress)>(
        &mut self,
        path: &Path,
        plan: &Plan,
        cancellable: &gio::Cancellable,
        mut progress: P,
    ) -> Report {
        let mut report = Report::default();
        let record = fs::read_to_string(path)
            .map_err(|error| error.to_string())
            .and_then(|text| journal::JobRecord::parse(&text));
        let record = match record {
            Ok(record) => record,
            Err(why) => {
                for step in &plan.steps {
                    report.items.push(failed_result(step, &why));
                }
                return report;
            }
        };
        let kind = record.kind;
        let items = record.items.clone();
        let journal = journal::Journal::reopen(journal::InterruptedJob {
            path: path.to_path_buf(),
            record,
        });
        let partial_note = journal.partial_note();
        let mut track = Track(Some(journal));
        let mut batch = Batch::default();
        // A resumed job has no undo.
        let mut builder = RecordBuilder::default();
        log_event(&format!("resuming {}", path.display()));
        let mut sizer = Sizer::new(Scope::User);
        let sizes: Vec<TreeSize> = items
            .iter()
            .map(|item| match (item.state.unfinished(), &item.target) {
                (true, Some(target)) if kind != journal::JobKind::Trash => {
                    let replaces = item.state == journal::ItemState::Pending
                        && item.answer == Some(journal::Answer::Replace);
                    sizer.item(&item.source, target, replaces)
                }
                (true, _) => tree_size(&item.source),
                (false, _) => TreeSize::default(),
            })
            .collect();
        let mut reporter = Reporter {
            progress: &mut progress,
            items_total: plan.steps.len(),
            items_done: 0,
            bytes_done: 0,
            bytes_total: total_bytes(&sizes),
            no_space: false,
            counted: None,
            partial_note: Some(partial_note),
        };
        let mut steps = plan.steps.iter();
        for (index, item) in items.iter().enumerate() {
            if !item.state.unfinished() {
                continue;
            }
            let Some(step) = steps.next() else {
                break;
            };
            batch.settle_if_due(sizes[index], &mut track, &mut report, &mut builder);
            if cancellable.is_cancelled() {
                // The name in the Trash that was reserved for it goes back.
                if kind == journal::JobKind::Trash
                    && !journal::keeps_stopped_jobs()
                    && item.state == journal::ItemState::Copying
                    && path_exists(&item.source, Scope::User)
                {
                    home_trash::clean_up_trash(item);
                }
                report.cancelled = true;
                report.items.push(cancelled_result(step));
                continue;
            }
            // An item that wasn't begun still has its answer to carry out.
            let mut target = item.target.clone();
            if kind != journal::JobKind::Trash
                && item.state == journal::ItemState::Pending
                && let Some(planned) = &item.target
            {
                batch.settle_before_replacing(planned, &mut track, &mut report, &mut builder);
                match resume_target(item, planned, &mut reporter, cancellable) {
                    Ok(chosen) => target = Some(chosen),
                    Err(stop) if stop.cancelled => {
                        report.cancelled = true;
                        report.items.push(cancelled_result(step));
                        continue;
                    }
                    Err(stop) => {
                        track.mark(index, journal::ItemState::Failed);
                        report.items.push(result(
                            step,
                            item.target.clone(),
                            ItemOutcome::Refused(stop.why),
                        ));
                        reporter.item_finished();
                        continue;
                    }
                }
            }
            // What is left to do for it, once its copy is on disk.
            let outcome: Result<(PathBuf, Option<Rest>), CopyStop> = match (kind, target) {
                (journal::JobKind::Trash, _) => {
                    home_trash::resume_trash(item, &mut reporter, Some(cancellable)).map(
                        |resumed| match resumed {
                            home_trash::Resumed::Done(entry) => (entry, None),
                            home_trash::Resumed::Copied { reserved, placed } => (
                                reserved.entry.clone(),
                                Some(Rest::Trash {
                                    reserved,
                                    placed,
                                    fresh: !placed,
                                    at: SystemTime::now(),
                                }),
                            ),
                        },
                    )
                }
                (_, None) => Err(CopyStop::failed("the record has no target")),
                (journal::JobKind::Copy, Some(target)) => {
                    track.begin(index, &target);
                    copy_tree_with(
                        &item.source,
                        &target,
                        &mut reporter,
                        Scope::User,
                        Scope::User,
                        Some(cancellable),
                        true,
                    )
                    .map_err(|stop| CopyStop {
                        why: stop.copied_line(),
                        ..stop
                    })
                    .map(|()| (target, Some(Rest::Copy)))
                }
                (journal::JobKind::Move, Some(target)) => {
                    resume_move(item, &target, &mut reporter, cancellable, &mut track, index).map(
                        |moved| match moved {
                            Moved::Renamed => (target, None),
                            Moved::Copied => (target, Some(Rest::Move)),
                        },
                    )
                }
            };
            if reporter.no_space {
                report.no_space = item.target.clone();
            }
            match outcome {
                Ok((target, rest)) => {
                    report.items.push(done_result(step, Some(target.clone())));
                    match rest {
                        Some(rest) => batch.add(index, &report, &item.source, &target, rest),
                        None => track.mark(index, journal::ItemState::Done),
                    }
                }
                Err(stop) => {
                    if !stop.cancelled {
                        track.mark(index, journal::ItemState::Failed);
                    }
                    report.cancelled |= stop.cancelled;
                    let outcome = match stop.cancelled {
                        true => ItemOutcome::Cancelled,
                        false => ItemOutcome::Failed(stop.why),
                    };
                    report
                        .items
                        .push(result(step, item.target.clone(), outcome));
                }
            }
            reporter.item_finished();
            log_event(
                &report
                    .items
                    .last()
                    .map(ItemResult::line)
                    .unwrap_or_default(),
            );
        }
        batch.settle(&mut track, &mut report, &mut builder);
        track.finish(report.cancelled);
        log_event("finished the resumed job");
        report
    }

    fn execute_undo<P: FnMut(Progress)>(
        &mut self,
        plan: &Plan,
        cancellable: &gio::Cancellable,
        mut progress: P,
    ) -> Report {
        log_event("starting undo");
        let mut reporter = Reporter {
            progress: &mut progress,
            items_total: plan.steps.len(),
            items_done: 0,
            bytes_done: 0,
            bytes_total: total_bytes(&plan_sizes(plan, &Decisions::from_plan(plan))),
            no_space: false,
            counted: None,
            partial_note: None,
        };
        let mut report = Report::default();
        // Copies an undone move between drives left at the old place.
        let mut arrived = Vec::new();
        let new_folder_undo = matches!(
            plan.undo.as_ref().map(|record| &record.kind),
            Some(RecordKind::NewFolder { .. })
        );

        for step in &plan.steps {
            if cancellable.is_cancelled() {
                report.cancelled = true;
                report.items.push(cancelled_result(step));
                continue;
            }

            if let Some(conflict) = step.conflict {
                report.items.push(result(
                    step,
                    None,
                    ItemOutcome::Refused(conflict.text().to_string()),
                ));
                reporter.item_finished();
                continue;
            }

            let source = step.source.clone();
            let target = step.target.clone();

            let mut stopped = false;
            let outcome: Result<Option<PathBuf>, String> = match step.action {
                Action::Restore => match (source, target) {
                    (Some(source), Some(target)) => {
                        restore_files(&source, &target, &mut reporter, Some(cancellable))
                            .map_err(|stop| {
                                stopped = stop.cancelled;
                                stop.why
                            })
                            .map(|()| Some(target))
                    }
                    _ => Err("the undo step is incomplete".to_string()),
                },
                Action::Trash => match source {
                    Some(source) => {
                        if new_folder_undo && !is_empty_dir(&source, plan.scope) {
                            Err("the folder is not empty".to_string())
                        } else {
                            // A copy of a read-only folder is read-only too,
                            // and the rename into the Trash writes to it.
                            if plan.scope == Scope::User
                                && let Ok(metadata) = fs::symlink_metadata(&source)
                                && metadata.is_dir()
                                && metadata.mode() & 0o200 == 0
                            {
                                set_folder_mode(&source, metadata.mode() & 0o7777 | 0o200);
                            }
                            trash_path(&source, plan.scope, &mut reporter, Some(cancellable))
                                .map_err(|stop| {
                                    stopped = stop.cancelled;
                                    stop.why
                                })
                                .map(|()| None)
                        }
                    }
                    None => Err("the undo step is incomplete".to_string()),
                },
                // Only an administrator New Folder undo plans this, and only an
                // empty folder is removed.
                Action::PermanentDelete => match source {
                    Some(source) if new_folder_undo => {
                        if !is_empty_dir(&source, plan.scope) {
                            Err("the folder is not empty".to_string())
                        } else {
                            gfile(&source, plan.scope)
                                .delete(gio::Cancellable::NONE)
                                .map(|()| None)
                                .map_err(|error| format!("could not delete it: {error}"))
                        }
                    }
                    _ => Err("undo only deletes an empty new folder".to_string()),
                },
                Action::Move => match (source, target) {
                    (Some(source), Some(target)) => move_item(
                        &source,
                        &target,
                        &mut reporter,
                        plan.scope,
                        plan.target_scope,
                        cancellable,
                    )
                    .map_err(|stop| {
                        if stop.arrived {
                            arrived.push(target.clone());
                        }
                        stopped = stop.cancelled;
                        stop.why
                    })
                    .map(|()| Some(target)),
                    _ => Err("the undo step is incomplete".to_string()),
                },
                Action::Rename => match (source, target) {
                    (Some(source), Some(target)) => {
                        rename_item(&source, &target, plan.scope, plan.target_scope)
                            .map(|()| Some(target))
                    }
                    _ => Err("the undo step is incomplete".to_string()),
                },
                _ => Err("the undo plan has an unsupported step".to_string()),
            };

            match outcome {
                Ok(target) => report.items.push(done_result(step, target)),
                Err(_) if stopped => {
                    report.cancelled = true;
                    report.items.push(cancelled_result(step));
                }
                Err(error) => report.items.push(result(
                    step,
                    step.target.clone(),
                    ItemOutcome::Failed(error),
                )),
            }
            reporter.item_finished();
            log_event(
                &report
                    .items
                    .last()
                    .map(ItemResult::line)
                    .unwrap_or_default(),
            );
        }

        // Undo cannot itself be undone, so the newest record is consumed even
        // when part of it was refused.
        self.undo.pop_back();
        if !arrived.is_empty() {
            self.push_undo(UndoRecord {
                kind: RecordKind::Copy {
                    copies: arrived,
                    replaced: Vec::new(),
                },
                scope: plan.scope,
                target_scope: plan.scope,
            });
        }
        log_event("finished undo");
        report
    }
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// What the planner needs to know about one path. The administrator scope
/// asks GVfs, because an admin path need not be readable by this process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PathFacts {
    exists: bool,
    is_dir: bool,
    is_symlink: bool,
}

fn path_facts(path: &Path, scope: Scope) -> PathFacts {
    if scope == Scope::User {
        return match fs::symlink_metadata(path) {
            Ok(metadata) => PathFacts {
                exists: true,
                is_dir: metadata.is_dir(),
                is_symlink: metadata.file_type().is_symlink(),
            },
            Err(_) => PathFacts::default(),
        };
    }
    match gfile(path, scope).query_info(
        "standard::type",
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        gio::Cancellable::NONE,
    ) {
        Ok(info) => PathFacts {
            exists: true,
            is_dir: info.file_type() == gio::FileType::Directory,
            is_symlink: info.file_type() == gio::FileType::SymbolicLink,
        },
        Err(_) => PathFacts::default(),
    }
}

fn path_exists(path: &Path, scope: Scope) -> bool {
    path_facts(path, scope).exists
}

/// Whether something can be put into `path`: it's a folder, or a link to one.
/// Only a destination is followed; an item that is a link stays the link.
fn is_folder(path: &Path, scope: Scope) -> bool {
    if scope == Scope::User {
        return path.is_dir();
    }
    gfile(path, scope).query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
        == gio::FileType::Directory
}

/// A file's identity: its device and inode.
type FileId = (u64, u64);

fn file_id(metadata: &fs::Metadata) -> FileId {
    (metadata.dev(), metadata.ino())
}

/// Whether two paths are one folder, however each is reached.
fn same_folder(one: &Path, other: &Path) -> bool {
    one == other
        || matches!(
            (fs::metadata(one), fs::metadata(other)),
            (Ok(one), Ok(other)) if file_id(&one) == file_id(&other)
        )
}

/// Every folder `to` is in, and itself, by identity and with links resolved.
fn enclosing(to: &Path) -> HashSet<FileId> {
    let real = fs::canonicalize(to).unwrap_or_else(|_| to.to_path_buf());
    real.ancestors()
        .filter_map(|folder| Some(file_id(&fs::metadata(folder).ok()?)))
        .collect()
}

/// Every folder that holds one of `sources`, by identity: the folders its path
/// names (a link among them as itself, since the path runs through it) and
/// the ones they really are.
fn holders(sources: &[PathBuf]) -> HashSet<FileId> {
    let parents: HashSet<&Path> = sources.iter().filter_map(|path| path.parent()).collect();
    let mut ids = HashSet::new();
    for parent in parents {
        let real = fs::canonicalize(parent).ok();
        for folder in parent
            .ancestors()
            .chain(real.iter().flat_map(|real| real.ancestors()))
        {
            ids.extend(fs::symlink_metadata(folder).ok().as_ref().map(file_id));
        }
    }
    ids
}

/// The question for a target that exists: whether it holds an item of the job.
fn target_conflict(target: &Path, holders: &HashSet<FileId>) -> Conflict {
    match fs::symlink_metadata(target) {
        Ok(metadata) if holders.contains(&file_id(&metadata)) => Conflict::TargetHoldsSource,
        _ => Conflict::TargetExists,
    }
}

fn unique_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths
        .iter()
        .filter(|path| seen.insert(*path))
        .cloned()
        .collect()
}

fn plan_trash(paths: &[PathBuf], scope: Scope) -> Plan {
    let mut steps: Vec<Step> = unique_paths(paths)
        .into_iter()
        .map(|path| Step {
            action: Action::Trash,
            conflict: (!path_exists(&path, scope)).then_some(Conflict::MissingSource),
            source: Some(path),
            target: None,
            keep_both: false,
            trash: None,
        })
        .collect();

    // Items on another drive are copied into the Trash on the main drive
    // (P2bm). When they don't fit there, none of them is started.
    let copied: Vec<PathBuf> = steps
        .iter()
        .filter(|step| step.conflict.is_none())
        .filter_map(|step| step.source.clone())
        .filter(|path| home_trash::route(path, scope) == home_trash::Route::Home)
        .collect();
    let mut trash_room = None;
    if !copied.is_empty()
        && let Some((free, size)) = filesystem_room(&home_trash::home_trash())
    {
        let needed: u64 = copied.iter().map(|path| tree_size(path).bytes).sum();
        let fits = trash_fits(needed, free, size);
        log_event(&format!(
            "trash: room check: {} item(s) from other drives need {needed} bytes, {free} free on the main drive{}",
            copied.len(),
            if fits { "" } else { ", short" }
        ));
        if !fits {
            for step in &mut steps {
                if step
                    .source
                    .as_ref()
                    .is_some_and(|path| copied.contains(path))
                {
                    step.conflict = Some(Conflict::NoRoomInTrash);
                }
            }
            trash_room = Some(TrashRoom {
                needed,
                free,
                paths: copied,
            });
        }
    }

    Plan {
        request: Request::Trash {
            paths: paths.to_vec(),
            scope,
        },
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room,
    }
}

/// Free bytes and size of the filesystem holding `path` (or its nearest
/// existing ancestor). `None` when GIO can't say: then there's no check.
fn filesystem_room(path: &Path) -> Option<(u64, u64)> {
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    let info = gio::File::for_path(existing)
        .query_filesystem_info("filesystem::free,filesystem::size", gio::Cancellable::NONE)
        .ok()?;
    if !info.has_attribute(gio::FILE_ATTRIBUTE_FILESYSTEM_FREE.as_str()) {
        return None;
    }
    Some((
        info.attribute_uint64(gio::FILE_ATTRIBUTE_FILESYSTEM_FREE.as_str()),
        info.attribute_uint64(gio::FILE_ATTRIBUTE_FILESYSTEM_SIZE.as_str()),
    ))
}

fn plan_compress(paths: &[PathBuf], name: &str, kind: ArchiveKind, scope: Scope) -> Plan {
    let request = Request::Compress {
        paths: paths.to_vec(),
        name: name.to_string(),
        kind,
        scope,
    };
    let empty = |problem: String| Plan {
        request: request.clone(),
        steps: Vec::new(),
        undo: None,
        problem: Some(problem),
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    };

    if scope == Scope::Admin {
        return empty("Compress isn't available in an administrator tab.".to_string());
    }
    if !kind.can_create() {
        return empty(format!("Gimbal can't create {} archives.", kind.label()));
    }

    let unique = unique_paths(paths);
    let Some(first) = unique.first() else {
        return empty("Nothing was selected to compress.".to_string());
    };
    let Some(parent) = first.parent().map(Path::to_path_buf) else {
        return empty("The selected items have no folder to compress into.".to_string());
    };
    if unique
        .iter()
        .any(|path| path.parent() != Some(parent.as_path()))
    {
        return empty("Compress needs every selected item in one folder.".to_string());
    }

    let target = parent.join(name);
    let conflict = if !is_valid_name(name) {
        Some(Conflict::InvalidName)
    } else if !is_folder(&parent, scope) {
        Some(Conflict::MissingDestination)
    } else if unique.iter().any(|path| !path_exists(path, scope)) {
        Some(Conflict::MissingSource)
    } else if path_exists(&target, scope) {
        Some(Conflict::NameTaken)
    } else {
        None
    };

    Plan {
        request,
        steps: vec![Step {
            action: Action::Compress,
            source: Some(parent),
            target: Some(target),
            conflict,
            keep_both: false,
            trash: None,
        }],
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

/// The archive's name without its whole archive extension: `photos.zip` and
/// `photos.tar.gz` both give `photos`.
fn archive_stem(path: &Path) -> String {
    let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else {
        return "Archive".to_string();
    };
    let lower = name.to_ascii_lowercase();
    if let Some(stem) = ARCHIVE_EXTENSIONS.iter().find_map(|extension| {
        let suffix = format!(".{extension}");
        (lower.len() > suffix.len() && lower.ends_with(&suffix))
            .then(|| name[..name.len() - suffix.len()].to_string())
    }) {
        return stem;
    }
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Archive".to_string())
}

#[allow(clippy::too_many_arguments)]
fn plan_extract(
    archive: &Path,
    entries: &[OsString],
    to: &Path,
    wrap: Option<OsString>,
    scope: Scope,
    password: Option<&Password>,
    access: PasswordAccess,
    remember: &dyn Fn(&crate::archive::ArchiveIndex),
) -> Plan {
    let request = Request::Extract {
        archive: archive.to_path_buf(),
        entries: entries.to_vec(),
        to: to.to_path_buf(),
        wrap: wrap.clone(),
        scope,
    };
    let empty = |problem: String, password_need: Option<PasswordProblem>| Plan {
        request: request.clone(),
        steps: Vec::new(),
        undo: None,
        problem: Some(problem),
        password_need,
        scope,
        target_scope: scope,
        trash_room: None,
    };
    let empty_error = |error: crate::archive::ArchiveError| {
        empty(password_message(&error, access), error.password_problem())
    };

    if scope == Scope::Admin {
        return empty(
            "Extracting into an administrator tab isn't available.".to_string(),
            None,
        );
    }
    if !fs::metadata(archive).is_ok_and(|metadata| metadata.is_file()) {
        return empty("The archive is missing.".to_string(), None);
    }
    if crate::archive::split_path(to).is_some() || to.starts_with(archive) {
        return empty(
            "Extracting into a folder inside an archive isn't available.".to_string(),
            None,
        );
    }
    if !is_folder(to, scope) {
        return empty("The destination folder is missing.".to_string(), None);
    }

    let limits = crate::archive::ArchiveLimits::default();
    let options = password.map_or_else(
        || crate::archive::ReadOptions::new(limits),
        |password| crate::archive::ReadOptions::with_password(limits, password),
    );
    let cancel = || false;
    let index = match crate::archive::list(archive, &options, &cancel) {
        Ok(index) => index,
        Err(error) => return empty_error(error),
    };
    remember(&index);
    // The question belongs before the job, never halfway through it.
    if password.is_none() && index.touches_encrypted(entries) {
        return empty_error(crate::archive::ArchiveError::PasswordNeeded {
            archive: archive.to_path_buf(),
        });
    }

    let mut reserved: HashSet<PathBuf> = HashSet::new();
    let mut steps = Vec::new();
    let mut planned_wrap = None;
    let holders = holders(&[archive.to_path_buf()]);

    if entries.is_empty() {
        let roots = index.children(crate::archive::ROOT);
        if roots.len() == 1 {
            let entry = &roots[0];
            let target = to.join(entry.name());
            let conflict = (!entry.unsafe_path && path_exists(&target, scope))
                .then(|| target_conflict(&target, &holders));
            steps.push(Step {
                action: Action::Extract,
                source: Some(archive.join(&entry.path)),
                target: Some(target),
                conflict,
                keep_both: false,
                trash: None,
            });
        } else if !roots.is_empty() {
            let name = wrap.unwrap_or_else(|| {
                let free = crate::archive::free_folder_name(to, &archive_stem(archive));
                free.file_name()
                    .map(OsStr::to_os_string)
                    .unwrap_or_else(|| OsString::from("Archive"))
            });
            let target = to.join(&name);
            planned_wrap = Some(name);
            steps.push(Step {
                action: Action::Extract,
                source: Some(archive.to_path_buf()),
                target: Some(target),
                conflict: None,
                keep_both: false,
                trash: None,
            });
        }
    } else {
        let mut unique: Vec<OsString> = Vec::new();
        for entry in entries {
            if !unique.contains(entry) {
                unique.push(entry.clone());
            }
        }
        for entry in unique {
            let Some(found) = index.entry(Path::new(&entry)) else {
                return empty_error(crate::archive::ArchiveError::NotFound {
                    entry: entry.clone(),
                });
            };
            let target = to.join(found.name());
            let conflict = if found.unsafe_path {
                None
            } else if path_exists(&target, scope) {
                Some(target_conflict(&target, &holders))
            } else {
                reserved.contains(&target).then_some(Conflict::AnotherItem)
            };
            if conflict.is_none() {
                reserved.insert(target.clone());
            }
            steps.push(Step {
                action: Action::Extract,
                source: Some(archive.join(&found.path)),
                target: Some(target),
                conflict,
                keep_both: false,
                trash: None,
            });
        }
    }

    let request = Request::Extract {
        archive: archive.to_path_buf(),
        entries: entries.to_vec(),
        to: to.to_path_buf(),
        wrap: planned_wrap,
        scope,
    };
    Plan {
        request,
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_open_archive_entry(
    archive: &Path,
    entry: &OsStr,
    app: Option<String>,
    chooser: bool,
    scope: Scope,
    password: Option<&Password>,
    access: PasswordAccess,
    remember: &dyn Fn(&crate::archive::ArchiveIndex),
) -> Plan {
    let request = Request::OpenArchiveEntry {
        archive: archive.to_path_buf(),
        entry: entry.to_os_string(),
        app,
        chooser,
        scope,
    };
    let empty = |problem: String, password_need: Option<PasswordProblem>| Plan {
        request: request.clone(),
        steps: Vec::new(),
        undo: None,
        problem: Some(problem),
        password_need,
        scope,
        target_scope: scope,
        trash_room: None,
    };
    let empty_error = |error: crate::archive::ArchiveError| {
        empty(password_message(&error, access), error.password_problem())
    };
    if scope == Scope::Admin {
        return empty(
            "Opening archive entries isn't available in an administrator tab.".to_string(),
            None,
        );
    }
    if !fs::metadata(archive).is_ok_and(|metadata| metadata.is_file()) {
        return empty("The archive is missing.".to_string(), None);
    }
    let limits = crate::archive::ArchiveLimits::default();
    let options = password.map_or_else(
        || crate::archive::ReadOptions::new(limits),
        |password| crate::archive::ReadOptions::with_password(limits, password),
    );
    let cancel = || false;
    let index = match crate::archive::list(archive, &options, &cancel) {
        Ok(index) => index,
        Err(error) => return empty_error(error),
    };
    remember(&index);
    let Some(found) = index.entry(Path::new(entry)) else {
        return empty_error(crate::archive::ArchiveError::NotFound {
            entry: entry.to_os_string(),
        });
    };
    if !found.is_file_data() {
        if found.is_folder() {
            return empty_error(crate::archive::ArchiveError::NotAFile {
                entry: entry.to_os_string(),
            });
        }
        // `read_entry` has the precise sentence for unsafe and unsupported
        // entries.
        let message = if found.unsafe_path {
            crate::archive::ArchiveError::UnsafeEntry {
                entry: entry.to_os_string(),
            }
            .to_string()
        } else if let Some(method) = &found.unsupported {
            crate::archive::ArchiveError::UnsupportedEntry {
                entry: entry.to_os_string(),
                method: method.clone(),
            }
            .to_string()
        } else {
            format!("{} is not a file.", entry.to_string_lossy())
        };
        return empty(message, None);
    }
    if found.encrypted && password.is_none() {
        return empty_error(crate::archive::ArchiveError::PasswordNeeded {
            archive: archive.to_path_buf(),
        });
    }

    Plan {
        request,
        steps: vec![Step {
            action: Action::Open,
            source: Some(archive.to_path_buf()),
            target: None,
            conflict: None,
            keep_both: false,
            trash: None,
        }],
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

/// A1's sentence for an entry an export leaves out, or `None` when the entry
/// can be copied out. Folders are allowed; A1 skips links and special files
/// inside them when it writes the tree.
fn export_refusal(
    entry: &crate::archive::Entry,
    archive: &Path,
    has_password: bool,
) -> Option<String> {
    if entry.encrypted && !has_password {
        Some(
            crate::archive::ArchiveError::PasswordNeeded {
                archive: archive.to_path_buf(),
            }
            .to_string(),
        )
    } else if entry.unsafe_path {
        Some(
            crate::archive::ArchiveError::UnsafeEntry {
                entry: entry.path.clone(),
            }
            .to_string(),
        )
    } else if let Some(method) = &entry.unsupported {
        Some(
            crate::archive::ArchiveError::UnsupportedEntry {
                entry: entry.path.clone(),
                method: method.clone(),
            }
            .to_string(),
        )
    } else if entry.kind == crate::archive::EntryKind::Symlink {
        Some("symbolic links are not extracted".to_string())
    } else if entry.kind == crate::archive::EntryKind::Other {
        Some("special files are not extracted".to_string())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_export_archive_entries(
    archive: &Path,
    entries: &[OsString],
    scope: Scope,
    password: Option<&Password>,
    access: PasswordAccess,
    remember: &dyn Fn(&crate::archive::ArchiveIndex),
) -> Plan {
    let request = Request::ExportArchiveEntries {
        archive: archive.to_path_buf(),
        entries: entries.to_vec(),
        scope,
    };
    let empty = |problem: String, password_need: Option<PasswordProblem>| Plan {
        request: request.clone(),
        steps: Vec::new(),
        undo: None,
        problem: Some(problem),
        password_need,
        scope,
        target_scope: scope,
        trash_room: None,
    };
    let empty_error = |error: crate::archive::ArchiveError| {
        empty(password_message(&error, access), error.password_problem())
    };
    if scope == Scope::Admin {
        return empty(
            "Copying out of an archive isn't available in an administrator tab.".to_string(),
            None,
        );
    }
    if entries.is_empty() {
        return empty(
            "Choose at least one item to hand to another app.".to_string(),
            None,
        );
    }
    if !fs::metadata(archive).is_ok_and(|metadata| metadata.is_file()) {
        return empty("The archive is missing.".to_string(), None);
    }
    let limits = crate::archive::ArchiveLimits::default();
    let options = password.map_or_else(
        || crate::archive::ReadOptions::new(limits),
        |password| crate::archive::ReadOptions::with_password(limits, password),
    );
    let cancel = || false;
    let index = match crate::archive::list(archive, &options, &cancel) {
        Ok(index) => index,
        Err(error) => return empty_error(error),
    };
    remember(&index);
    if password.is_none() && index.touches_encrypted(entries) {
        return empty_error(crate::archive::ArchiveError::PasswordNeeded {
            archive: archive.to_path_buf(),
        });
    }

    let mut steps = Vec::with_capacity(entries.len());
    let mut exportable = 0usize;
    let mut first_refusal: Option<String> = None;
    for entry in entries {
        let inner = Path::new(entry);
        let found = index.entry(inner).or_else(|| {
            index
                .children("")
                .iter()
                .find(|candidate| candidate.unsafe_path && Path::new(&candidate.path) == inner)
        });
        let refusal = match found {
            Some(found) => export_refusal(found, archive, password.is_some()),
            None => Some(
                crate::archive::ArchiveError::NotFound {
                    entry: entry.clone(),
                }
                .to_string(),
            ),
        };
        if refusal.is_none() {
            exportable += 1;
        } else if first_refusal.is_none() {
            first_refusal = refusal;
        }
        steps.push(Step {
            action: Action::Export,
            source: Some(archive.join(inner)),
            target: None,
            conflict: None,
            keep_both: false,
            trash: None,
        });
    }
    if exportable == 0 {
        return empty(
            first_refusal.unwrap_or_else(|| "Nothing could be handed to another app.".to_string()),
            None,
        );
    }

    Plan {
        request,
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

/// The refusal text for automation: the same sentence, with the one thing an
/// agent or the CLI can do about it.
fn password_message(error: &crate::archive::ArchiveError, access: PasswordAccess) -> String {
    match (access, error.password_problem()) {
        (PasswordAccess::Automation, Some(_)) => {
            format!("{error} Unlock it in the Gimbal window first.")
        }
        _ => error.to_string(),
    }
}

/// The plan of a resume or a clean-up: one step per item the stopped job
/// hadn't finished, in the journal's order (P2bn).
fn plan_interrupted(request: &Request, path: &Path) -> Plan {
    let mut plan = Plan {
        request: request.clone(),
        steps: Vec::new(),
        undo: None,
        problem: None,
        password_need: None,
        scope: Scope::User,
        target_scope: Scope::User,
        trash_room: None,
    };
    let record = match fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| journal::JobRecord::parse(&text))
    {
        Ok(record) => record,
        Err(why) => {
            plan.problem = Some(format!("the interrupted job's record can't be read: {why}"));
            return plan;
        }
    };
    let action = match record.kind {
        journal::JobKind::Copy => Action::Copy,
        journal::JobKind::Move => Action::Move,
        journal::JobKind::Trash => Action::Trash,
    };
    plan.steps = record
        .items
        .iter()
        .filter(|item| item.state.unfinished())
        .map(|item| Step {
            action,
            source: Some(item.source.clone()),
            target: item.target.clone(),
            conflict: None,
            keep_both: false,
            trash: None,
        })
        .collect();
    plan
}

/// Clean Up after a stopped job (P2bn): Gimbal's own partial files in the
/// targets it was writing, folders it made that are still empty, and unused
/// trash reservations. Originals, finished copies and items already in
/// `Trash/files` stay. The journal goes.
fn execute_clean_up(path: &Path, plan: &Plan) -> Report {
    let mut report = Report::default();
    let record = fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| journal::JobRecord::parse(&text));
    let Ok(record) = record else {
        return report;
    };
    let mut steps = plan.steps.iter();
    for item in record.items.iter().filter(|item| item.state.unfinished()) {
        let Some(step) = steps.next() else {
            break;
        };
        if item.state == journal::ItemState::Copying {
            match record.kind {
                journal::JobKind::Trash => home_trash::clean_up_trash(item),
                journal::JobKind::Copy | journal::JobKind::Move => {
                    if let Some(target) = &item.target {
                        remove_partials(&item.source, target);
                    }
                }
            }
        }
        report.items.push(done_result(step, item.target.clone()));
        log_event(&format!(
            "journal: cleaned up after {} ({})",
            item.source.display(),
            match item.state {
                journal::ItemState::Copying => "its partial copy",
                _ => "nothing of it was half-done",
            }
        ));
    }
    journal::remove(path);
    report
}

/// Remove Gimbal's partial files under `target` (or beside it, for a file),
/// then the folders under it that nothing had arrived in yet, deepest first:
/// they're empty and the originals in `source` aren't. A copy that is whole
/// is recorded as unfinished too until its group is settled (`batch`), and
/// stays exactly as it is, with its empty folders.
fn remove_partials(source: &Path, target: &Path) {
    let part = durable::part_path(target);
    let _ = fs::remove_file(&part);
    let Ok(metadata) = fs::symlink_metadata(target) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    fn walk(original: &Path, folder: &Path) {
        let Ok(entries) = fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let from = original.join(entry.file_name());
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir {
                walk(&from, &path);
            } else if durable::is_part_name(&entry.file_name())
                // The original has a file of that name: this is its copy.
                && fs::symlink_metadata(&from).is_err()
            {
                let _ = fs::remove_file(&path);
            }
        }
        // `remove_dir` only removes an empty folder. One whose original is
        // empty as well, or can't be read, stays.
        if fs::read_dir(original).is_ok_and(|mut entries| entries.next().is_some()) {
            let _ = fs::remove_dir(folder);
        }
    }
    walk(source, target);
}

fn plan_delete_permanent(paths: &[PathBuf], scope: Scope, helper: bool) -> Plan {
    // P2bt: the helper's items sit in folders the user can list, so their
    // existence is read directly, not through an `admin://` request.
    let look = if helper { Scope::User } else { scope };
    let steps = unique_paths(paths)
        .into_iter()
        .map(|path| Step {
            action: Action::PermanentDelete,
            conflict: (!path_exists(&path, look)).then_some(Conflict::MissingSource),
            source: Some(path),
            target: None,
            keep_both: false,
            trash: None,
        })
        .collect();
    Plan {
        request: Request::DeletePermanent {
            paths: paths.to_vec(),
            scope,
            helper,
        },
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

fn plan_take_ownership(paths: &[PathBuf], scope: Scope) -> Plan {
    let steps = unique_paths(paths)
        .into_iter()
        .map(|path| Step {
            action: Action::TakeOwnership,
            conflict: (!path_exists(&path, Scope::User)).then_some(Conflict::MissingSource),
            source: Some(path),
            target: None,
            keep_both: false,
            trash: None,
        })
        .collect();
    Plan {
        request: Request::TakeOwnership {
            paths: paths.to_vec(),
            scope,
        },
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

fn plan_copy_or_move(
    paths: &[PathBuf],
    to: &Path,
    is_move: bool,
    scope: Scope,
    target_scope: Scope,
    helper: bool,
) -> Plan {
    let destination_is_folder = is_folder(to, target_scope);
    let mut reserved: HashSet<PathBuf> = HashSet::new();
    let mut steps = Vec::new();
    // P2bt: the helper's sources sit in folders the user can list, so they
    // are looked at directly, not through an `admin://` request.
    let look = if helper { Scope::User } else { scope };
    let holders = holders(paths);
    let enclosing = enclosing(to);

    for source in unique_paths(paths) {
        let facts = path_facts(&source, look);
        let name = source.file_name().map(OsStr::to_os_string);
        let mut target = name
            .as_deref()
            .map(|name| to.join(name))
            .unwrap_or_else(|| to.to_path_buf());
        let mut conflict = None;
        let mut keep_both = false;

        if !facts.exists {
            conflict = Some(Conflict::MissingSource);
        } else if !destination_is_folder {
            conflict = Some(Conflict::MissingDestination);
        } else {
            let is_folder = facts.is_dir && !facts.is_symlink;
            let holds_target =
                || fs::symlink_metadata(&source).is_ok_and(|m| enclosing.contains(&file_id(&m)));
            if is_folder && (to.starts_with(&source) || holds_target()) {
                conflict = Some(Conflict::FolderIntoItself);
            } else if source
                .parent()
                .is_some_and(|parent| same_folder(parent, to))
            {
                if is_move {
                    conflict = Some(Conflict::AlreadyThere);
                } else {
                    keep_both = true;
                    if let Ok(free) = free_copy_name(&target, &reserved, target_scope, is_folder) {
                        target = free;
                    }
                }
            } else if path_exists(&target, target_scope) {
                conflict = Some(target_conflict(&target, &holders));
            } else if reserved.contains(&target) {
                conflict = Some(Conflict::AnotherItem);
            }
        }

        if conflict.is_none() {
            reserved.insert(target.clone());
        }

        steps.push(Step {
            action: if is_move { Action::Move } else { Action::Copy },
            source: Some(source),
            target: Some(target),
            conflict,
            keep_both,
            trash: None,
        });
    }

    let request = if is_move {
        Request::Move {
            paths: paths.to_vec(),
            to: to.to_path_buf(),
            scope,
            target_scope,
        }
    } else {
        Request::Copy {
            paths: paths.to_vec(),
            to: to.to_path_buf(),
            scope,
            target_scope,
            helper,
        }
    };

    Plan {
        request,
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope,
        trash_room: None,
    }
}

fn plan_rename(path: &Path, name: &str, scope: Scope) -> Plan {
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let target = parent.join(name);

    let conflict = if !is_valid_name(name) {
        Some(Conflict::InvalidName)
    } else if !path_exists(path, scope) {
        Some(Conflict::MissingSource)
    } else if target != path && path_exists(&target, scope) {
        Some(Conflict::NameTaken)
    } else {
        None
    };

    Plan {
        request: Request::Rename {
            path: path.to_path_buf(),
            name: name.to_string(),
            scope,
        },
        steps: vec![Step {
            action: Action::Rename,
            source: Some(path.to_path_buf()),
            target: Some(target),
            conflict,
            keep_both: false,
            trash: None,
        }],
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

fn plan_new_folder(name: &str, in_folder: &Path, scope: Scope) -> Plan {
    let target = in_folder.join(name);

    let conflict = if !is_valid_name(name) {
        Some(Conflict::InvalidName)
    } else if !is_folder(in_folder, scope) {
        Some(Conflict::MissingDestination)
    } else if path_exists(&target, scope) {
        Some(Conflict::NameTaken)
    } else {
        None
    };

    Plan {
        request: Request::NewFolder {
            name: name.to_string(),
            in_folder: in_folder.to_path_buf(),
            scope,
        },
        steps: vec![Step {
            action: Action::NewFolder,
            source: Some(in_folder.to_path_buf()),
            target: Some(target),
            conflict,
            keep_both: false,
            trash: None,
        }],
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

/// Plan one zero-byte file. The collision check is only a preview: the
/// exclusive create at execution time is the final guard against a name that
/// appears after this plan.
fn plan_new_file(name: &str, in_folder: &Path, scope: Scope) -> Plan {
    let target = in_folder.join(name);

    let conflict = if !is_valid_name(name) {
        Some(Conflict::InvalidName)
    } else if !is_folder(in_folder, scope) {
        Some(Conflict::MissingDestination)
    } else if path_exists(&target, scope) {
        Some(Conflict::NameTaken)
    } else {
        None
    };

    Plan {
        request: Request::NewFile {
            name: name.to_string(),
            in_folder: in_folder.to_path_buf(),
            scope,
        },
        steps: vec![Step {
            action: Action::NewFile,
            source: Some(in_folder.to_path_buf()),
            target: Some(target),
            conflict,
            keep_both: false,
            trash: None,
        }],
        undo: None,
        problem: None,
        password_need: None,
        scope,
        target_scope: scope,
        trash_room: None,
    }
}

fn plan_restore(backend: &dyn TrashBackend, items: &[TrashIdentity]) -> Plan {
    let request = Request::Restore {
        items: items.to_vec(),
    };
    let mut unique: Vec<TrashIdentity> = Vec::new();
    for item in items {
        if !unique.iter().any(|seen| seen.uri() == item.uri()) {
            unique.push(item.clone());
        }
    }

    let listed = match backend.list() {
        Ok(listed) => listed,
        Err(error) => {
            return Plan {
                request,
                steps: Vec::new(),
                undo: None,
                problem: Some(error.to_string()),
                password_need: None,
                scope: Scope::User,
                target_scope: Scope::User,
                trash_room: None,
            };
        }
    };

    let mut reserved = HashSet::new();
    let mut steps = Vec::new();
    for requested in unique {
        let Some(item) = listed
            .iter()
            .find(|candidate| candidate.uri() == requested.uri())
        else {
            steps.push(Step {
                action: Action::Restore,
                source: None,
                target: None,
                conflict: Some(Conflict::MissingSource),
                keep_both: false,
                trash: Some(requested),
            });
            continue;
        };

        let identity = item.identity().clone();
        if !requested.agrees_with(&identity) {
            steps.push(Step {
                action: Action::Restore,
                source: None,
                target: identity.original().map(Path::to_path_buf),
                conflict: Some(Conflict::Changed),
                keep_both: false,
                trash: Some(identity),
            });
            continue;
        }

        let Some(original) = identity.original().map(Path::to_path_buf) else {
            steps.push(Step {
                action: Action::Restore,
                source: None,
                target: None,
                conflict: Some(Conflict::MissingOriginal),
                keep_both: false,
                trash: Some(identity),
            });
            continue;
        };

        let conflict = match original.parent() {
            None => Some(Conflict::MissingParent),
            Some(parent) if !parent.is_dir() => Some(Conflict::MissingParent),
            Some(parent) if !parent_is_writable(parent, Scope::User) => {
                Some(Conflict::ParentNotWritable)
            }
            Some(_) if fs::symlink_metadata(&original).is_ok() => Some(Conflict::TargetExists),
            Some(_) => reserved
                .contains(&original)
                .then_some(Conflict::AnotherItem),
        };

        if conflict.is_none() {
            reserved.insert(original.clone());
        }
        steps.push(Step {
            action: Action::Restore,
            source: None,
            target: Some(original),
            conflict,
            keep_both: false,
            trash: Some(identity),
        });
    }

    Plan {
        request,
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope: Scope::User,
        target_scope: Scope::User,
        trash_room: None,
    }
}

fn plan_empty(backend: &dyn TrashBackend) -> Plan {
    let request = Request::EmptyTrash;
    match backend.list() {
        Ok(items) => Plan {
            request,
            steps: items
                .into_iter()
                .map(|item| Step {
                    action: Action::Empty,
                    source: None,
                    target: None,
                    conflict: None,
                    keep_both: false,
                    trash: Some(item.identity().clone()),
                })
                .collect(),
            undo: None,
            problem: None,
            password_need: None,
            scope: Scope::User,
            target_scope: Scope::User,
            trash_room: None,
        },
        Err(error) => Plan {
            request,
            steps: Vec::new(),
            undo: None,
            problem: Some(error.to_string()),
            password_need: None,
            scope: Scope::User,
            target_scope: Scope::User,
            trash_room: None,
        },
    }
}

/// Plan only the selected identities. It deliberately never calls `list`, so a
/// stale or missing item cannot turn into an empty-the-whole-Trash fallback.
/// Each item is queried once through its validated Trash URI for a readable
/// plan; the final check still happens inside `delete_checked`.
fn plan_selected(backend: &dyn TrashBackend, items: &[TrashIdentity]) -> Plan {
    let request = Request::DeleteSelected {
        items: items.to_vec(),
    };
    if items.is_empty() {
        return Plan {
            request,
            steps: Vec::new(),
            undo: None,
            problem: Some("no Trash items were selected".to_string()),
            password_need: None,
            scope: Scope::User,
            target_scope: Scope::User,
            trash_room: None,
        };
    }

    let mut seen: Vec<TrashUri> = Vec::new();
    let mut steps = Vec::new();
    for identity in items {
        if let Some(previous) = seen.iter().find(|uri| *uri == identity.uri()) {
            if items
                .iter()
                .find(|candidate| candidate.uri() == previous)
                .is_some_and(|candidate| candidate != identity)
            {
                return Plan {
                    request,
                    steps: Vec::new(),
                    undo: None,
                    problem: Some("the selected Trash items are inconsistent".to_string()),
                    password_need: None,
                    scope: Scope::User,
                    target_scope: Scope::User,
                    trash_room: None,
                };
            }
            continue;
        }
        seen.push(identity.uri().clone());

        let conflict = match backend.query_item(identity.uri()) {
            Ok(fresh) => match identity.compare_object(fresh.identity()) {
                ObjectComparison::Same => None,
                ObjectComparison::Changed => Some(Conflict::Changed),
                ObjectComparison::Unverifiable => Some(Conflict::Unverified),
            },
            // Missing is reported as skipped by the checked delete. A backend
            // failure stays a per-item failure instead of disabling the whole
            // selected plan.
            Err(TrashError::Missing) => None,
            Err(_) => None,
        };
        steps.push(Step {
            action: Action::DeleteSelected,
            source: None,
            target: None,
            conflict,
            keep_both: false,
            trash: Some(identity.clone()),
        });
    }

    Plan {
        request,
        steps,
        undo: None,
        problem: None,
        password_need: None,
        scope: Scope::User,
        target_scope: Scope::User,
        trash_room: None,
    }
}

/// Whether the original parent's access metadata says this process may write
/// there. A failed query is a refusal, never an optimistic guess.
fn parent_is_writable(path: &Path, scope: Scope) -> bool {
    gfile(path, scope)
        .query_info(
            gio::FILE_ATTRIBUTE_ACCESS_CAN_WRITE.as_str(),
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )
        .map(|info| info.boolean(gio::FILE_ATTRIBUTE_ACCESS_CAN_WRITE.as_str()))
        .unwrap_or(false)
}

fn plan_undo(record: Option<&UndoRecord>) -> Plan {
    let mut steps = Vec::new();
    let undo_scope = record.map(|record| record.scope).unwrap_or(Scope::User);

    if let Some(record) = record {
        match &record.kind {
            RecordKind::Trash { items } => {
                let freed = HashSet::new();
                steps.extend(items.iter().map(|trashed| restore_step(trashed, &freed)));
            }
            RecordKind::Copy { copies, replaced } => {
                let mut freed = HashSet::new();
                steps.extend(
                    copies
                        .iter()
                        .map(|copy| undo_copy_step(copy, record.target_scope, &mut freed)),
                );
                steps.extend(replaced.iter().map(|trashed| restore_step(trashed, &freed)));
            }
            RecordKind::Move {
                pairs,
                arrived,
                replaced,
            } => {
                // A place the undo empties by moving its item back is free
                // for the item that was replaced there.
                let mut freed = HashSet::new();
                steps.extend(pairs.iter().map(|(source, target)| {
                    let conflict = if fs::symlink_metadata(target).is_err() {
                        Some(Conflict::MissingSource)
                    } else if fs::symlink_metadata(source).is_ok() {
                        Some(Conflict::TargetExists)
                    } else {
                        freed.insert(target.clone());
                        None
                    };
                    Step {
                        action: Action::Move,
                        source: Some(target.clone()),
                        target: Some(source.clone()),
                        conflict,
                        keep_both: false,
                        trash: None,
                    }
                }));
                steps.extend(
                    arrived
                        .iter()
                        .map(|copy| undo_copy_step(copy, record.target_scope, &mut freed)),
                );
                steps.extend(replaced.iter().map(|trashed| restore_step(trashed, &freed)));
            }
            RecordKind::Rename { from, to } => {
                let conflict = if fs::symlink_metadata(to).is_err() {
                    Some(Conflict::MissingSource)
                } else if fs::symlink_metadata(from).is_ok() {
                    Some(Conflict::TargetExists)
                } else {
                    None
                };
                steps.push(Step {
                    action: Action::Rename,
                    source: Some(to.clone()),
                    target: Some(from.clone()),
                    conflict,
                    keep_both: false,
                    trash: None,
                });
            }
            RecordKind::NewFolder { path } => {
                let conflict = if fs::symlink_metadata(path).is_err() {
                    Some(Conflict::MissingSource)
                } else if !is_empty_dir(path, undo_scope) {
                    Some(Conflict::NotEmpty)
                } else {
                    None
                };
                // An administrator location has no trash. The folder is only
                // removed while it is still empty, so deleting it loses nothing.
                let action = if undo_scope == Scope::Admin {
                    Action::PermanentDelete
                } else {
                    Action::Trash
                };
                steps.push(Step {
                    action,
                    source: Some(path.clone()),
                    target: None,
                    conflict,
                    keep_both: false,
                    trash: None,
                });
            }
            RecordKind::Compress {
                archive,
                size,
                modified,
            } => {
                let conflict = match fs::symlink_metadata(archive) {
                    Err(_) => Some(Conflict::MissingSource),
                    Ok(metadata) => {
                        let changed =
                            metadata.len() != *size || metadata.modified().ok() != *modified;
                        if changed {
                            Some(Conflict::Changed)
                        } else if record.target_scope == Scope::Admin {
                            Some(Conflict::NoAdminTrash)
                        } else {
                            None
                        }
                    }
                };
                steps.push(Step {
                    action: Action::Trash,
                    source: Some(archive.clone()),
                    target: None,
                    conflict,
                    keep_both: false,
                    trash: None,
                });
            }
            RecordKind::Restore { items, replaced } => {
                let mut freed = HashSet::new();
                for restored in items {
                    let conflict = if fs::symlink_metadata(&restored.path).is_err() {
                        Some(Conflict::MissingSource)
                    } else if !restored.is_still_there() {
                        Some(Conflict::Changed)
                    } else {
                        freed.insert(restored.path.clone());
                        None
                    };
                    steps.push(Step {
                        action: Action::Trash,
                        source: Some(restored.path.clone()),
                        target: None,
                        conflict,
                        keep_both: false,
                        trash: None,
                    });
                }
                steps.extend(replaced.iter().map(|trashed| restore_step(trashed, &freed)));
            }
        }
    }

    Plan {
        request: Request::Undo,
        steps,
        undo: record.cloned(),
        problem: None,
        password_need: None,
        scope: record.map(|record| record.scope).unwrap_or(Scope::User),
        target_scope: record
            .map(|record| record.target_scope)
            .unwrap_or(Scope::User),
        trash_room: None,
    }
}

/// Trash one copy a job made, which frees its place.
fn undo_copy_step(copy: &Path, scope: Scope, freed: &mut HashSet<PathBuf>) -> Step {
    let conflict = if fs::symlink_metadata(copy).is_err() {
        Some(Conflict::MissingSource)
    } else if scope == Scope::Admin {
        Some(Conflict::NoAdminTrash)
    } else {
        freed.insert(copy.to_path_buf());
        None
    };
    Step {
        action: Action::Trash,
        source: Some(copy.to_path_buf()),
        target: None,
        conflict,
        keep_both: false,
        trash: None,
    }
}

fn restore_step(trashed: &Trashed, freed: &HashSet<PathBuf>) -> Step {
    let entry = match &trashed.entry {
        Some(files) => {
            let still_recorded = fs::symlink_metadata(files).is_ok_and(|metadata| {
                match (trashed.entry_dev, trashed.entry_ino) {
                    (Some(dev), Some(ino)) => metadata.dev() == dev && metadata.ino() == ino,
                    _ => true,
                }
            });
            still_recorded.then(|| files.clone())
        }
        // Only an older record without a discovered entry path may search by
        // the original/date metadata. A recorded path that is gone or now
        // names another inode is not silently replaced.
        None => find_trash_entry(&trashed.original, trashed.at).map(|entry| entry.files),
    };

    match entry {
        Some(files) => Step {
            action: Action::Restore,
            source: Some(files),
            target: Some(trashed.original.clone()),
            conflict: (fs::symlink_metadata(&trashed.original).is_ok()
                && !freed.contains(&trashed.original))
            .then_some(Conflict::TargetExists),
            keep_both: false,
            trash: None,
        },
        None => Step {
            action: Action::Restore,
            source: None,
            target: Some(trashed.original.clone()),
            conflict: Some(Conflict::MissingSource),
            keep_both: false,
            trash: None,
        },
    }
}

// ---------------------------------------------------------------------------
// Doing it through GIO
// ---------------------------------------------------------------------------

struct CompressedArchive {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Default)]
struct RecordBuilder {
    trashed: Vec<Trashed>,
    copies: Vec<PathBuf>,
    move_pairs: Vec<(PathBuf, PathBuf)>,
    arrived: Vec<PathBuf>,
    replaced: Vec<Trashed>,
    rename: Option<(PathBuf, PathBuf)>,
    new_folder: Option<PathBuf>,
    archive: Option<CompressedArchive>,
    restored: Vec<Restored>,
}

impl RecordBuilder {
    /// A Replace put `trashed` in the Trash. An undo puts it back, unless it was
    /// an earlier item of this job, which went to the same place (`again`): one
    /// that was moved goes back to where it came from, and a copy is in the
    /// Trash already, where an undo puts it.
    fn replace(&mut self, mut trashed: Trashed, again: bool) {
        if again {
            let place = trashed.original.clone();
            if let Some(at) = self.move_pairs.iter().position(|(_, to)| *to == place) {
                trashed.original = self.move_pairs.remove(at).0;
            } else if self.forget(&place) {
                return;
            }
        }
        self.replaced.push(trashed);
    }

    /// Drop what this job copied or restored to `place`. Whether it had.
    fn forget(&mut self, place: &Path) -> bool {
        let made =
            |record: &Self| record.copies.len() + record.arrived.len() + record.restored.len();
        let before = made(self);
        self.copies.retain(|copy| copy != place);
        self.arrived.retain(|copy| copy != place);
        self.restored.retain(|item| item.path != place);
        made(self) < before
    }

    fn into_record(
        self,
        request: &Request,
        scope: Scope,
        target_scope: Scope,
    ) -> Option<UndoRecord> {
        let kind = match request {
            Request::Trash { .. } if !self.trashed.is_empty() => RecordKind::Trash {
                items: self.trashed,
            },
            Request::Copy { .. } | Request::Extract { .. }
                if !self.copies.is_empty() || !self.replaced.is_empty() =>
            {
                RecordKind::Copy {
                    copies: self.copies,
                    replaced: self.replaced,
                }
            }
            Request::Move { .. }
                if !self.move_pairs.is_empty()
                    || !self.arrived.is_empty()
                    || !self.replaced.is_empty() =>
            {
                RecordKind::Move {
                    pairs: self.move_pairs,
                    arrived: self.arrived,
                    replaced: self.replaced,
                }
            }
            Request::Rename { .. } => {
                let (from, to) = self.rename?;
                RecordKind::Rename { from, to }
            }
            Request::NewFolder { .. } => RecordKind::NewFolder {
                path: self.new_folder?,
            },
            Request::Compress { .. } => {
                let archive = self.archive?;
                RecordKind::Compress {
                    archive: archive.path,
                    size: archive.size,
                    modified: archive.modified,
                }
            }
            Request::Restore { .. } if !self.restored.is_empty() || !self.replaced.is_empty() => {
                RecordKind::Restore {
                    items: self.restored,
                    replaced: self.replaced,
                }
            }
            _ => return None,
        };

        Some(UndoRecord {
            kind,
            scope,
            target_scope,
        })
    }
}

/// The inner archive path a step writes. A whole archive's wrap step has the
/// archive itself as its source and therefore an empty inner path.
fn inner_of_step(step: &Step, archive: &Path) -> PathBuf {
    step.source
        .as_deref()
        .and_then(|source| source.strip_prefix(archive).ok())
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn skip_reason_text(reason: crate::archive::SkipReason) -> &'static str {
    match reason {
        crate::archive::SkipReason::AlreadyExists => "it already exists",
        crate::archive::SkipReason::Symlink => "symbolic links are not extracted",
        crate::archive::SkipReason::SpecialFile => "special files are not extracted",
    }
}

/// Gimbal's own archive-open cache, under its cache directory.
pub fn archive_open_cache_root() -> PathBuf {
    glib::user_cache_dir()
        .join("gimbal-files")
        .join("archive-open")
}

/// Gimbal's own archive-out cache: copies handed to another application, one
/// folder per content provider.
pub fn archive_export_cache_root() -> PathBuf {
    glib::user_cache_dir()
        .join("gimbal-files")
        .join("archive-out")
}

/// Whether a folder name is one [`next_cache_id`] made: `<pid>-<nanos>-<n>`.
fn is_cache_id(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let parts: Vec<&str> = name.split('-').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Remove `<root>/<id>` folders older than 24 hours, for either archive cache
/// root (`archive-open` or `archive-out`). Only direct children of `root` are
/// touched, and each candidate is canonicalised and checked against the
/// canonical root, so a symlink to a user folder is never followed or removed.
/// Returns how many folders were removed.
///
/// The sweep also refuses outright when `root` or its parent is itself a
/// symlink (it could point at a user folder whose subfolders are old), and it
/// only removes names [`next_cache_id`] could have made.
pub fn clean_archive_cache(root: &Path, now: SystemTime) -> usize {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let is_real_dir = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
    };
    if !is_real_dir(root) || !root.parent().is_some_and(is_real_dir) {
        return 0;
    }
    let Ok(canonical_root) = root.canonicalize() else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(&canonical_root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir())
            || !is_cache_id(&entry.file_name())
        {
            continue;
        }
        let Ok(canonical) = path.canonicalize() else {
            continue;
        };
        if canonical.parent() != Some(canonical_root.as_path()) {
            continue;
        }
        let Ok(modified) = fs::metadata(&canonical).and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if now.duration_since(modified).unwrap_or_default() >= MAX_AGE
            && fs::remove_dir_all(&canonical).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Sweep both archive caches and return `(archive-open, archive-out)`.
pub fn clean_archive_caches(now: SystemTime) -> (usize, usize) {
    (
        clean_archive_cache(&archive_open_cache_root(), now),
        clean_archive_cache(&archive_export_cache_root(), now),
    )
}

fn next_cache_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

impl FileOperations {
    /// Copy the selected entries into one fresh folder under `archive-out`.
    /// The provider that asked for them turns the folder's files into URIs.
    /// A cancelled export, and one where nothing was written, removes the
    /// folder again.
    fn execute_export_archive_entries<P: FnMut(Progress)>(
        &self,
        plan: &Plan,
        cancellable: &gio::Cancellable,
        mut progress: P,
        access: PasswordAccess,
    ) -> Report {
        let Request::ExportArchiveEntries { archive, .. } = &plan.request else {
            return Report::default();
        };
        let mut reporter = Reporter {
            progress: &mut progress,
            items_total: plan.steps.len(),
            items_done: 0,
            bytes_done: 0,
            bytes_total: None,
            no_space: false,
            counted: None,
            partial_note: None,
        };
        reporter.report();

        let directory = archive_export_cache_root().join(next_cache_id());
        if let Err(error) = fs::create_dir_all(&directory) {
            let reason = format!("Could not create the export cache folder: {error}");
            let items = plan
                .steps
                .iter()
                .map(|step| result(step, None, ItemOutcome::Failed(reason.clone())))
                .collect();
            return Report {
                cancelled: false,
                items,
                ..Report::default()
            };
        }

        let limits = crate::archive::ArchiveLimits::default();
        let password = self.password_for(archive, access);
        let options = password.as_ref().map_or_else(
            || crate::archive::ReadOptions::new(limits),
            |password| crate::archive::ReadOptions::with_password(limits, password),
        );
        let cancel = || cancellable.is_cancelled();
        let index = self.index_for(archive, &options, &cancel);
        let mut items = Vec::with_capacity(plan.steps.len());
        let mut wrote_one = false;
        let mut password_need = None;

        for step in &plan.steps {
            if cancellable.is_cancelled() {
                items.push(result(step, None, ItemOutcome::Cancelled));
                continue;
            }
            let inner = inner_of_step(step, archive);
            let outcome = match &index {
                Err(error) => {
                    if let Some(need) = error.password_problem() {
                        password_need = Some(need);
                    }
                    error.to_string()
                }
                Ok(index) => {
                    let found = index.entry(&inner).or_else(|| {
                        index.children("").iter().find(|candidate| {
                            candidate.unsafe_path && Path::new(&candidate.path) == inner
                        })
                    });
                    if let Some(reason) =
                        found.and_then(|found| export_refusal(found, archive, password.is_some()))
                    {
                        items.push(result(step, None, ItemOutcome::Refused(reason)));
                        reporter.item_finished();
                        reporter.report();
                        continue;
                    }
                    let Some(name) = inner.file_name() else {
                        items.push(result(
                            step,
                            None,
                            ItemOutcome::Refused("the entry has no name".to_string()),
                        ));
                        reporter.item_finished();
                        reporter.report();
                        continue;
                    };
                    let target = directory.join(name);
                    let extracted = {
                        let mut on_bytes = |entry_progress: crate::archive::Progress| {
                            reporter.bytes_done = entry_progress.bytes_done;
                            reporter.bytes_total = entry_progress.bytes_total;
                            reporter.report();
                        };
                        crate::archive::extract_one_from_index(
                            archive,
                            index,
                            &inner,
                            &target,
                            crate::archive::ConflictPolicy::Skip,
                            &options,
                            &cancel,
                            &mut on_bytes,
                        )
                    };
                    reporter.bytes_done = 0;
                    reporter.bytes_total = None;
                    match extracted {
                        Ok(_) => {
                            wrote_one = true;
                            items.push(done_result(step, Some(target)));
                            reporter.item_finished();
                            reporter.report();
                            continue;
                        }
                        Err(_error) if cancellable.is_cancelled() => {
                            items.push(result(step, None, ItemOutcome::Cancelled));
                            reporter.item_finished();
                            reporter.report();
                            continue;
                        }
                        Err(error) => {
                            if let Some(need) = error.password_problem() {
                                password_need = Some(need);
                            }
                            error.to_string()
                        }
                    }
                }
            };
            items.push(result(step, None, ItemOutcome::Refused(outcome)));
            reporter.item_finished();
            reporter.report();
        }

        if cancellable.is_cancelled() || !wrote_one {
            let _ = fs::remove_dir_all(&directory);
        }
        let report = Report {
            cancelled: cancellable.is_cancelled(),
            items,
            password_need,
            no_space: None,
        };
        // The cache never grows without bound; the sweep is on the worker.
        clean_archive_caches(SystemTime::now());
        log_event(&report.lines().join(" | "));
        report
    }

    fn execute_open_archive_entry<P: FnMut(Progress)>(
        &self,
        plan: &Plan,
        cancellable: &gio::Cancellable,
        mut progress: P,
        access: PasswordAccess,
    ) -> Report {
        let mut reporter = Reporter {
            progress: &mut progress,
            items_total: 1,
            items_done: 0,
            bytes_done: 0,
            bytes_total: None,
            no_space: false,
            counted: None,
            partial_note: None,
        };
        reporter.report();
        let step = plan.steps.first();
        let Request::OpenArchiveEntry { archive, entry, .. } = &plan.request else {
            return Report::default();
        };
        let Some(step) = step else {
            return Report::default();
        };

        let directory = archive_open_cache_root().join(next_cache_id());
        let name = Path::new(entry)
            .file_name()
            .map(OsStr::to_os_string)
            .unwrap_or_else(|| OsString::from("entry"));
        let target = directory.join(&name);
        let mut password_need = None;

        let written = (|| -> Result<PathBuf, String> {
            fs::create_dir_all(&directory)
                .map_err(|error| format!("Could not create the open cache folder: {error}"))?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .map_err(|error| format!("Could not create the read-only copy: {error}"))?;
            let limits = crate::archive::ArchiveLimits::default();
            let password = self.password_for(archive, access);
            let options = password.as_ref().map_or_else(
                || crate::archive::ReadOptions::new(limits),
                |password| crate::archive::ReadOptions::with_password(limits, password),
            );
            let cancel = || cancellable.is_cancelled();
            let read = self
                .index_for(archive, &options, &cancel)
                .and_then(|index| {
                    crate::archive::read_entry_from_index(
                        archive,
                        &index,
                        Path::new(entry),
                        &mut file,
                        &options,
                        &cancel,
                    )
                });
            drop(file);
            match read {
                Ok(_) => {}
                Err(error) => {
                    if let Some(need) = error.password_problem() {
                        password_need = Some(need);
                    }
                    let _ = fs::remove_dir_all(&directory);
                    return Err(error.to_string());
                }
            }
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o444))
                .map_err(|error| format!("Could not make the copy read-only: {error}"))?;
            Ok(target)
        })();
        if written.is_err() {
            let _ = fs::remove_dir_all(&directory);
        }

        let report = match written {
            Ok(target) => {
                reporter.items_done = 1;
                reporter.report();
                Report {
                    cancelled: false,
                    items: vec![done_result(step, Some(target))],
                    ..Report::default()
                }
            }
            Err(_) if cancellable.is_cancelled() => Report {
                cancelled: true,
                items: vec![result(step, None, ItemOutcome::Cancelled)],
                ..Report::default()
            },
            Err(reason) => Report {
                cancelled: false,
                items: vec![result(step, None, ItemOutcome::Refused(reason))],
                password_need,
                no_space: None,
            },
        };

        // The cache never grows without bound; the sweep is on the worker.
        clean_archive_caches(SystemTime::now());
        log_event(
            &report
                .items
                .last()
                .map(ItemResult::line)
                .unwrap_or_default(),
        );
        report
    }
}

struct Reporter<'a> {
    progress: &'a mut dyn FnMut(Progress),
    items_total: usize,
    items_done: usize,
    bytes_done: u64,
    bytes_total: Option<u64>,
    /// Set when a write failed because the target filesystem is full
    /// (`ENOSPC`, by its code), for the summary (P2bl).
    no_space: bool,
    /// Entries found so far while a big folder is still being counted
    /// (P2bt); `None` once the total is known.
    counted: Option<u64>,
    /// Where a journalled job notes which version of a big file it's copying
    /// (`journal::PartialNote`), so a resume knows whether it changed since.
    partial_note: Option<PathBuf>,
}

impl Reporter<'_> {
    fn report(&mut self) {
        (self.progress)(Progress {
            items_done: self.items_done,
            items_total: self.items_total,
            bytes_done: self.bytes_done,
            bytes_total: self.bytes_total,
            counted: self.counted,
        });
    }

    /// Whether what a cancel leaves half-done stays, for a resume to continue:
    /// the job has a record, and is stopped because the app is closing.
    fn kept_for_next_time(&self) -> bool {
        self.partial_note.is_some() && journal::keeps_stopped_jobs()
    }

    fn item_finished(&mut self) {
        self.items_done += 1;
        self.report();
    }
}

/// How much there is to an item, with everything in it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TreeSize {
    bytes: u64,
    entries: u64,
}

impl std::ops::Add for TreeSize {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            entries: self.entries + other.entries,
        }
    }
}

/// Adds up what a job of copies takes, item by item.
struct Sizer<'a> {
    scope: Scope,
    /// What the job itself will have put at each target by then.
    put: HashMap<&'a Path, TreeSize>,
}

impl<'a> Sizer<'a> {
    fn new(scope: Scope) -> Self {
        Self {
            scope,
            put: HashMap::new(),
        }
    }

    /// `source`, copied to `target`. When it replaces what is there, that is
    /// copied as well if it goes to the Trash from another drive.
    fn item(&mut self, source: &Path, target: &'a Path, replaces: bool) -> TreeSize {
        let mine = tree_size(source);
        let there = self.put.insert(target, mine);
        let far = |folder| home_trash::route_in(folder, self.scope) == home_trash::Route::Home;
        match replaces && target.parent().is_some_and(far) {
            true => mine + there.unwrap_or_else(|| tree_size(target)),
            false => mine,
        }
    }
}

/// What each step of `plan` copies, in the plan's order, now that its questions
/// are answered: nothing when it doesn't run.
fn plan_sizes(plan: &Plan, decisions: &Decisions) -> Vec<TreeSize> {
    let copies = plan
        .steps
        .iter()
        .any(|step| matches!(step.action, Action::Copy | Action::Move));
    // A delete that copies items from other drives into the Trash on
    // the main drive shows their bytes (P2bm).
    let trashes = !copies && matches!(plan.request, Request::Trash { .. });
    let mut sizer = Sizer::new(plan.target_scope);
    plan.steps
        .iter()
        .map(|step| {
            let Some(source) = step.source.as_deref() else {
                return TreeSize::default();
            };
            if !copies {
                let copied = trashes
                    && step.conflict.is_none()
                    && home_trash::route(source, plan.scope) == home_trash::Route::Home;
                return match copied {
                    true => tree_size(source),
                    false => TreeSize::default(),
                };
            }
            let answer = step
                .decision_key()
                .and_then(|key| decisions.decision_for(&key));
            match (step.conflict, answer, step.target.as_deref()) {
                (None, _, Some(target)) => sizer.item(source, target, false),
                (Some(conflict), Some(Decision::Replace), Some(target))
                    if conflict.allows(Decision::Replace) =>
                {
                    sizer.item(source, target, true)
                }
                // It goes to another name.
                (Some(_), Some(Decision::KeepBoth), _) | (None, _, None) => tree_size(source),
                _ => TreeSize::default(),
            }
        })
        .collect()
}

/// The bytes of all of `sizes`, or `None` when nothing is copied.
fn total_bytes(sizes: &[TreeSize]) -> Option<u64> {
    let total: u64 = sizes.iter().map(|size| size.bytes).sum();
    (total > 0).then_some(total)
}

fn tree_size(path: &Path) -> TreeSize {
    let mut size = TreeSize {
        bytes: 0,
        entries: 1,
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                let inside = tree_size(&entry.path());
                size.bytes += inside.bytes;
                size.entries += inside.entries;
            }
        }
        Ok(metadata) => size.bytes = metadata.len(),
        Err(_) => {}
    }
    size
}

/// Why a copy ended without everything in place.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CopyStop {
    /// In words. For entries that were left out, it names them.
    why: String,
    /// Cancel stopped it, which isn't a failure.
    cancelled: bool,
    /// Some entries couldn't be copied, and everything else was.
    left_out: bool,
    /// Its top folder was made, so what was copied is there.
    arrived: bool,
}

impl CopyStop {
    /// A copy that never began, or one whose file didn't arrive.
    fn failed(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            cancelled: false,
            left_out: false,
            arrived: false,
        }
    }

    /// Cancel. No original was removed; `arrived` says whether any of the
    /// copy is there.
    fn cancelled(arrived: bool) -> Self {
        Self {
            cancelled: true,
            arrived,
            ..Self::failed("cancelled")
        }
    }

    /// The copy is there, but the originals weren't removed.
    fn kept_both(why: String) -> Self {
        Self {
            arrived: true,
            ..Self::failed(why)
        }
    }

    /// The item's line in a copy's report.
    fn copied_line(&self) -> String {
        match self.left_out && self.arrived {
            true => format!("{}; everything else was copied", self.why),
            false => self.why.clone(),
        }
    }

    /// The item's line in a move's report.
    fn moved_line(self) -> Self {
        let why = match self.left_out && self.arrived {
            true => format!(
                "{}; everything else was copied, and the original was kept",
                self.why
            ),
            false => self.why,
        };
        Self { why, ..self }
    }
}

/// Copy a file, symlink or folder tree. A symlink stays a symlink. An entry
/// that can't be copied is left out and the rest goes on; only Cancel and a
/// full drive stop it.
#[allow(clippy::too_many_arguments)]
fn copy_tree(
    src: &Path,
    dst: &Path,
    reporter: &mut Reporter<'_>,
    scope: Scope,
    target_scope: Scope,
    cancellable: Option<&gio::Cancellable>,
) -> Result<(), CopyStop> {
    copy_tree_with(src, dst, reporter, scope, target_scope, cancellable, false)
}

/// P2bs: the entries under `path` through `scope`, never following a link,
/// asking `cancellable` between folders. A total for the progress bar, so a
/// folder that can't be listed counts as one entry rather than failing.
fn count_tree(
    path: &Path,
    scope: Scope,
    cancellable: &gio::Cancellable,
    counting: &mut dyn FnMut(u64),
) -> Result<u64, String> {
    let mut count = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(entry) = stack.pop() {
        if cancellable.is_cancelled() {
            return Err("cancelled".to_string());
        }
        count += 1;
        if count.is_multiple_of(200) {
            counting(count);
        }
        let facts = path_facts(&entry, scope);
        // Only for the bar: a folder that can't be listed yet (Make Mine
        // opens it on the way) counts as one entry.
        if facts.is_dir
            && !facts.is_symlink
            && let Ok(names) = child_names(&entry, scope)
        {
            stack.extend(names.into_iter().map(|name| entry.join(name)));
        }
    }
    Ok(count)
}

fn child_names(folder: &Path, scope: Scope) -> Result<Vec<OsString>, String> {
    let entries = gfile(folder, scope)
        .enumerate_children(
            "standard::name",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )
        .map_err(|error| format!("couldn't list {}: {error}", folder.display()))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("couldn't list {}: {error}", folder.display()))?;
        names.push(entry.name().into_os_string());
    }
    Ok(names)
}

/// P2bs: count the entries (shown as the bar's units through the byte
/// fields, since one item may hold thousands), then run `visit` on each.
fn with_entry_progress(
    path: &Path,
    scope: Scope,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
    visit: &mut dyn FnMut(&Path, &mut Reporter<'_>) -> Result<(), String>,
) -> Result<(), String> {
    // P2bt: "Counting… N items" while the count runs.
    let total = count_tree(path, scope, cancellable, &mut |found| {
        reporter.counted = Some(found);
        reporter.report();
    })?;
    reporter.counted = None;
    reporter.bytes_total = Some(reporter.bytes_total.unwrap_or(0) + total);
    reporter.report();
    visit(path, reporter)
}

/// P2bt: delete the user's own tree with [`tree::delete_tree`] on half the
/// cores. The bar shows the count while the folder is listed, then entries
/// deleted against the total (through the byte fields, as P2bs did).
fn delete_tree_reporting(
    path: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
) -> Result<(), String> {
    let base_done = reporter.bytes_done;
    let base_total = reporter.bytes_total.unwrap_or(0);
    let path = tree::resolve_item(path).map_err(|error| error.to_string())?;
    let outcome = tree::delete_tree(
        &path,
        tree::worker_threads(),
        true,
        &|| cancellable.is_cancelled(),
        &mut |progress| {
            match progress {
                tree::TreeProgress::Counting(found) => reporter.counted = Some(found),
                tree::TreeProgress::Working { done, total } => {
                    reporter.counted = None;
                    reporter.bytes_total = Some(base_total + total);
                    reporter.bytes_done = base_done + done;
                }
            }
            reporter.report();
        },
    );
    reporter.counted = None;
    if outcome.cancelled {
        return Err("cancelled".to_string());
    }
    match (outcome.failed, outcome.failures.first()) {
        (0, _) => Ok(()),
        (1, Some(first)) => Err(first.clone()),
        (failed, Some(first)) => Err(format!("{first} (and {} more)", failed - 1)),
        (_, None) => Err("some items couldn't be deleted".to_string()),
    }
}

/// P2bs: delete a tree through `scope` (`admin://` for an administrator
/// tab's own Delete since P2bt; tests use the user's own files), bottom-up: files and links
/// first (a link is removed, never followed), each folder once it is empty.
/// Cancel stops between entries; what is gone stays gone.
fn delete_tree_via(
    path: &Path,
    scope: Scope,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
) -> Result<(), String> {
    fn delete(
        path: &Path,
        scope: Scope,
        reporter: &mut Reporter<'_>,
        cancellable: &gio::Cancellable,
    ) -> Result<(), String> {
        if cancellable.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let facts = path_facts(path, scope);
        if facts.is_dir && !facts.is_symlink {
            for name in child_names(path, scope)? {
                delete(&path.join(name), scope, reporter, cancellable)?;
            }
        }
        gfile(path, scope)
            .delete(gio::Cancellable::NONE)
            .map_err(|error| format!("couldn't delete {}: {error}", path.display()))?;
        reporter.bytes_done += 1;
        reporter.report();
        Ok(())
    }
    with_entry_progress(path, scope, reporter, cancellable, &mut |path, reporter| {
        delete(path, scope, reporter, cancellable)
    })
}

/// `copy_tree`, or with `resume` the same copy continued after an
/// interruption (P2bn): folders that exist are reused, a file already under
/// its final name is kept while it matches the original, and a partial file is
/// continued when its original hasn't changed. A file that differs from its
/// original is never replaced: the two may both hold the user's work.
#[allow(clippy::too_many_arguments)]
fn copy_tree_with(
    src: &Path,
    dst: &Path,
    reporter: &mut Reporter<'_>,
    scope: Scope,
    target_scope: Scope,
    cancellable: Option<&gio::Cancellable>,
    resume: bool,
) -> Result<(), CopyStop> {
    let mut copy = TreeCopy {
        top: src,
        scope,
        target_scope,
        cancellable,
        resume,
        arrived: false,
        left_out: Vec::new(),
        more_left_out: 0,
    };
    reporter.no_space = false;
    let halted = copy.entry(src, dst, reporter).err();
    match halted {
        Some(Halt::Cancelled) => return Err(CopyStop::cancelled(copy.arrived)),
        Some(Halt::Full(why)) => {
            return Err(CopyStop {
                arrived: copy.arrived,
                ..CopyStop::failed(why)
            });
        }
        None => {}
    }
    if copy.left_out.is_empty() {
        return Ok(());
    }
    let mut why = copy.left_out.join("; ");
    if copy.more_left_out > 0 {
        why.push_str(&format!(" (and {} more)", copy.more_left_out));
    }
    Err(CopyStop {
        left_out: true,
        arrived: copy.arrived,
        ..CopyStop::failed(why)
    })
}

/// What ends a copy at once; anything else leaves one entry out.
#[derive(Debug, PartialEq, Eq)]
enum Halt {
    Cancelled,
    /// The target drive is full, so nothing more would fit.
    Full(String),
}

/// How many entries that were left out are named.
const NAME_LEFT_OUT: usize = 3;

/// One running copy of an item.
struct TreeCopy<'a> {
    /// The item itself.
    top: &'a Path,
    scope: Scope,
    target_scope: Scope,
    cancellable: Option<&'a gio::Cancellable>,
    resume: bool,
    /// The item is a folder and its copy was made.
    arrived: bool,
    /// The first [`NAME_LEFT_OUT`] entries left out, in words.
    left_out: Vec<String>,
    more_left_out: usize,
}

impl TreeCopy<'_> {
    fn is_cancelled(&self) -> bool {
        self.cancellable
            .is_some_and(|cancellable| cancellable.is_cancelled())
    }

    /// `src` couldn't be copied: stop everything, or go on without it.
    fn left_out(&mut self, src: &Path, why: String, full: bool) -> Result<(), Halt> {
        if self.is_cancelled() {
            return Err(Halt::Cancelled);
        }
        if full {
            return Err(Halt::Full(why));
        }
        log_event(&format!("copy: left out {}: {why}", src.display()));
        if self.left_out.len() == NAME_LEFT_OUT {
            self.more_left_out += 1;
            return Ok(());
        }
        // The item's own line names the item already.
        let shown = src.display().to_string();
        self.left_out.push(match src == self.top {
            true => why,
            false if why.contains(&shown) => why,
            false => format!("couldn't copy {shown}: {why}"),
        });
        Ok(())
    }

    fn entry(&mut self, src: &Path, dst: &Path, reporter: &mut Reporter<'_>) -> Result<(), Halt> {
        if self.is_cancelled() {
            return Err(Halt::Cancelled);
        }
        let facts = path_facts(src, self.scope);
        if !facts.exists {
            return self.left_out(src, "the source is gone".to_string(), false);
        }
        if facts.is_dir && !facts.is_symlink {
            return self.folder(src, dst, reporter);
        }
        match self.file(src, dst, facts.is_symlink, reporter) {
            Ok(()) => Ok(()),
            Err(why) => self.left_out(src, why, reporter.no_space),
        }
    }

    fn folder(&mut self, src: &Path, dst: &Path, reporter: &mut Reporter<'_>) -> Result<(), Halt> {
        let reuse = self.resume && fs::symlink_metadata(dst).is_ok_and(|m| m.is_dir());
        if !reuse && let Err(error) = make_folder_or(dst, self.target_scope) {
            let full = error.matches(gio::IOErrorEnum::NoSpace);
            reporter.no_space |= full;
            return self.left_out(src, error.to_string(), full);
        }
        if src == self.top {
            self.arrived = true;
        }
        // Into an administrator folder the copy belongs to root, with the
        // mode a new folder gets there.
        let look = (self.target_scope == Scope::User)
            .then(|| FolderLook::of(src, self.scope))
            .flatten();
        if let Some(look) = &look {
            look.start(dst);
        }
        let entries = gfile(src, self.scope).enumerate_children(
            "standard::name",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        );
        let denied = |error: glib::Error| access::name_denied(src, true, &error.to_string());
        match entries {
            Err(error) => self.left_out(src, denied(error), false)?,
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            let name = entry.name();
                            self.entry(&src.join(&name), &dst.join(&name), reporter)?;
                        }
                        // The enumerator can't go on after an error.
                        Err(error) => {
                            self.left_out(src, denied(error), false)?;
                            break;
                        }
                    }
                }
            }
        }
        // Now that everything is in it. Nautilus does the same: it reads the
        // attributes just before the copy and sets them after it
        // (`nautilus-50.2.2/src/nautilus-file-operations.c:4153` and `:4333`).
        if let Some(look) = &look {
            look.finish(dst);
        }
        Ok(())
    }

    /// Anything but a folder.
    fn file(
        &self,
        src: &Path,
        dst: &Path,
        is_symlink: bool,
        reporter: &mut Reporter<'_>,
    ) -> Result<(), String> {
        let there = self.resume && fs::symlink_metadata(dst).is_ok();
        if self.scope == Scope::User && self.target_scope == Scope::User && !is_symlink {
            if let Some(kind) = special_kind(src) {
                return Err(match src == self.top {
                    true => format!("it's {kind}, which can't be copied"),
                    false => format!("{} is {kind}, which can't be copied", src.display()),
                });
            }
            if there {
                // Stopped after the file got its final name and before its
                // hidden one went (`fsutil::place`). It stays only when the
                // original has a file of that name, whose copy it is.
                let part = durable::part_path(dst);
                let theirs = part.file_name().map(|name| src.with_file_name(name));
                if theirs.is_none_or(|theirs| fs::symlink_metadata(theirs).is_err()) {
                    let _ = fs::remove_file(part);
                }
                match durable::finished_copy(src, dst).map_err(|error| error.to_string())? {
                    durable::Finished::Whole => {
                        reporter.bytes_done += fs::metadata(src).map(|m| m.len()).unwrap_or(0);
                        reporter.report();
                        return Ok(());
                    }
                    durable::Finished::Spoiled => {
                        fs::remove_file(dst).map_err(|error| error.to_string())?;
                    }
                    durable::Finished::Changed => {
                        return Err(format!(
                            "{} and the original no longer match (one of them changed after the \
                             copy stopped), so both were left as they are",
                            dst.display()
                        ));
                    }
                }
            }
            // P2bn: a hidden partial name, flushed, then placed (`durable`).
            return durable::copy_file(src, dst, reporter, self.cancellable, self.resume)
                .map_err(|error| access::name_denied(src, true, &error));
        }
        if there && is_symlink {
            return Ok(());
        }
        copy_with_gio(
            src,
            dst,
            reporter,
            self.scope,
            self.target_scope,
            self.cancellable,
        )
    }
}

/// What kind of special file this is, in words; `None` for a regular one.
fn special_kind(path: &Path) -> Option<&'static str> {
    use std::os::unix::fs::FileTypeExt;
    let kind = fs::symlink_metadata(path).ok()?.file_type();
    if kind.is_fifo() {
        Some("a pipe")
    } else if kind.is_socket() {
        Some("a socket")
    } else if kind.is_char_device() || kind.is_block_device() {
        Some("a device")
    } else {
        None
    }
}

/// Copy a symlink, or any file from or to an administrator location.
fn copy_with_gio(
    src: &Path,
    dst: &Path,
    reporter: &mut Reporter<'_>,
    scope: Scope,
    target_scope: Scope,
    cancellable: Option<&gio::Cancellable>,
) -> Result<(), String> {
    // ALL_METADATA includes the owner, and root may set it, so a copy into
    // an administrator folder kept the user's ownership: a user-owned file
    // inside a system folder. Into an administrator folder the copy belongs
    // to root, as `sudo cp` would make it.
    let flags = if target_scope == Scope::Admin {
        gio::FileCopyFlags::NOFOLLOW_SYMLINKS
    } else {
        gio::FileCopyFlags::NOFOLLOW_SYMLINKS | gio::FileCopyFlags::ALL_METADATA
    };
    let mut last = 0u64;
    let mut report_progress = |current: i64, _total: i64| {
        let current = current.max(0) as u64;
        if current > last {
            reporter.bytes_done += current - last;
            last = current;
            reporter.report();
        }
    };
    let result = gfile(src, scope).copy(
        &gfile(dst, target_scope),
        flags,
        cancellable,
        Some(&mut report_progress),
    );
    if let Err(error) = result {
        reporter.no_space |= error.matches(gio::IOErrorEnum::NoSpace);
        return Err(access::name_denied(src, true, &error.to_string()));
    }
    let size = gfile(src, scope)
        .query_info(
            "standard::size",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )
        .map(|info| info.size().max(0) as u64)
        .unwrap_or(0);
    if last < size {
        reporter.bytes_done += size - last;
    }
    Ok(())
}

/// The mode and modification time a copied folder takes from its original.
struct FolderLook {
    mode: u32,
    modified: Option<SystemTime>,
}

impl FolderLook {
    fn of(folder: &Path, scope: Scope) -> Option<Self> {
        if scope == Scope::User {
            let metadata = fs::metadata(folder).ok()?;
            return Some(Self {
                mode: metadata.mode() & 0o7777,
                modified: metadata.modified().ok(),
            });
        }
        let info = gfile(folder, scope)
            .query_info(
                "unix::mode,time::modified,time::modified-nsec",
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                gio::Cancellable::NONE,
            )
            .ok()?;
        let since = std::time::Duration::new(
            info.attribute_uint64("time::modified"),
            info.attribute_uint32("time::modified-nsec"),
        );
        Some(Self {
            mode: info.attribute_uint32("unix::mode") & 0o7777,
            modified: UNIX_EPOCH.checked_add(since),
        })
    }

    /// Before anything goes into the copy: a private folder is private from
    /// the start, and a read-only one can still be filled.
    fn start(&self, copy: &Path) {
        set_folder_mode(copy, self.mode | 0o700);
    }

    /// After the last entry, since each new entry changes a folder's time.
    fn finish(&self, copy: &Path) {
        if let Some(modified) = self.modified {
            let times = fs::FileTimes::new().set_modified(modified);
            let set = fs::File::open(copy).and_then(|folder| folder.set_times(times));
            if let Err(error) = set {
                log_event(&format!(
                    "copy: the time of {} wasn't kept: {error}",
                    copy.display()
                ));
            }
        }
        if self.mode & 0o700 != 0o700 {
            set_folder_mode(copy, self.mode);
        }
    }
}

/// Set a copied folder's mode. A drive that keeps none (FAT, exFAT) refuses,
/// which isn't a failure of the copy.
fn set_folder_mode(folder: &Path, mode: u32) {
    if let Err(error) = fs::set_permissions(folder, fs::Permissions::from_mode(mode)) {
        log_event(&format!(
            "copy: the permissions of {} weren't kept: {error}",
            folder.display()
        ));
    }
}

/// Rename an item, also a read-only folder: moving a folder somewhere else
/// writes to the folder itself, so the owner's write bit is on for the rename
/// and what it was afterwards.
fn rename_own(from: &Path, to: &Path) -> std::io::Result<()> {
    let result = fs::rename(from, to);
    match (&result, fs::symlink_metadata(from)) {
        (Err(error), Ok(metadata))
            if error.kind() == std::io::ErrorKind::PermissionDenied
                && metadata.is_dir()
                && metadata.mode() & 0o200 == 0 =>
        {
            let mode = metadata.mode() & 0o7777;
            let writable = |mode| fs::Permissions::from_mode(mode);
            fs::set_permissions(from, writable(mode | 0o200))?;
            let result = fs::rename(from, to);
            let now = if result.is_ok() { to } else { from };
            fs::set_permissions(now, writable(mode))?;
            result
        }
        _ => result,
    }
}

/// How an item got to its new place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moved {
    /// By a rename: it's done.
    Renamed,
    /// By a copy to another drive. The originals are still there, and go
    /// ([`remove_moved`]) once the copy is on disk.
    Copied,
}

/// The first half of a move of the user's own item. Never falls back to GIO's
/// copy-and-delete: to another drive the item is copied, after `copying` was
/// told. A cancel or a failure keeps every original.
fn move_or_copy(
    src: &Path,
    dst: &Path,
    reporter: &mut Reporter<'_>,
    target_scope: Scope,
    cancellable: &gio::Cancellable,
    copying: &mut dyn FnMut(),
) -> Result<Moved, CopyStop> {
    match rename_with_gio(src, dst, Scope::User, target_scope) {
        Ok(()) => return Ok(Moved::Renamed),
        Err(error) if crosses_filesystems(&error) => {}
        Err(error) => return Err(CopyStop::failed(error.to_string())),
    }
    copying();
    // An entry left out means no original is removed.
    copy_tree(
        src,
        dst,
        reporter,
        Scope::User,
        target_scope,
        Some(cancellable),
    )
    .map_err(CopyStop::moved_line)?;
    if cancellable.is_cancelled() {
        return Err(CopyStop::cancelled(true));
    }
    Ok(Moved::Copied)
}

fn rename_with_gio(
    src: &Path,
    dst: &Path,
    scope: Scope,
    target_scope: Scope,
) -> Result<(), glib::Error> {
    gfile(src, scope).move_(
        &gfile(dst, target_scope),
        gio::FileCopyFlags::NOFOLLOW_SYMLINKS
            | gio::FileCopyFlags::ALL_METADATA
            | gio::FileCopyFlags::NO_FALLBACK_FOR_MOVE,
        gio::Cancellable::NONE,
        None,
    )
}

/// The second half of a move to another drive: remove the originals after a
/// checked copy (Kyle, Dec 9, P2bm), no longer trashed. With one Trash on the
/// main drive a second-drive move would otherwise be copied twice. When the
/// copy doesn't match, both stay. The copy is on disk already.
fn remove_moved(src: &Path, dst: &Path) -> Result<(), CopyStop> {
    match home_trash::remove_after_copy(src, dst) {
        Ok(()) => Ok(()),
        Err(home_trash::Removal::Mismatch(why)) => Err(CopyStop::kept_both(format!(
            "copied to {}, but the original didn't match the copy ({why}), so both are kept",
            dst.display()
        ))),
        Err(home_trash::Removal::Partial(why)) => Err(CopyStop::failed(format!(
            "copied to {}, but part of the original couldn't be removed: {why}",
            dst.display()
        ))),
    }
}

/// Move one item from start to finish: an undo's, or one from an administrator
/// location. A job's own moves share the flush between items (`batch`).
fn move_item(
    src: &Path,
    dst: &Path,
    reporter: &mut Reporter<'_>,
    scope: Scope,
    target_scope: Scope,
    cancellable: &gio::Cancellable,
) -> Result<(), CopyStop> {
    if scope == Scope::User {
        let moved = move_or_copy(src, dst, reporter, target_scope, cancellable, &mut || {})?;
        if moved == Moved::Copied {
            // P2bn: on disk before any original goes.
            durable::flush(dst);
            remove_moved(src, dst)?;
        }
        return Ok(());
    }
    match rename_with_gio(src, dst, scope, target_scope) {
        Ok(()) => Ok(()),
        Err(error) if crosses_filesystems(&error) => {
            copy_tree(src, dst, reporter, scope, target_scope, Some(cancellable))
                .map_err(CopyStop::moved_line)?;
            if cancellable.is_cancelled() {
                return Err(CopyStop::cancelled(true));
            }
            // An administrator source keeps today's rule: its trash, through
            // GVfs. If it can't be trashed, both copies stay.
            if let Err(stop) = trash_path(src, scope, reporter, gio::Cancellable::NONE) {
                return Err(CopyStop::kept_both(format!(
                    "copied to {} but could not trash the source, so both copies remain: {}",
                    dst.display(),
                    stop.why
                )));
            }
            Ok(())
        }
        Err(error) => Err(CopyStop::failed(error.to_string())),
    }
}

/// Where a resume puts an item that wasn't begun, after carrying out what the
/// person answered about a target that was in the way: a free name, or the old
/// target in the Trash. Something in the way that nobody was asked about stays
/// as it is.
fn resume_target(
    item: &journal::JobItem,
    planned: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
) -> Result<PathBuf, CopyStop> {
    if !path_exists(planned, Scope::User) {
        return Ok(planned.to_path_buf());
    }
    if !path_exists(&item.source, Scope::User) {
        // A move that was only a rename may be done without a record of it.
        // With a question to it, something is at the target either way.
        return match item.answer {
            None => Ok(planned.to_path_buf()),
            Some(_) => Err(CopyStop::failed("the source is gone")),
        };
    }
    match item.answer {
        Some(journal::Answer::KeepBoth) => {
            // A copy into its own folder was planned with a "(copy)" name.
            let name = item.source.file_name().or(planned.file_name());
            let base = planned.with_file_name(name.unwrap_or_default());
            let is_folder = path_facts(&item.source, Scope::User).is_dir;
            free_copy_name(&base, &HashSet::new(), Scope::User, is_folder).map_err(CopyStop::failed)
        }
        Some(journal::Answer::Replace) => {
            let conflict = target_conflict(planned, &holders(std::slice::from_ref(&item.source)));
            if !conflict.allows(Decision::Replace) {
                return Err(CopyStop::failed(conflict.text()));
            }
            trash_and_record(planned, Scope::User, reporter, Some(cancellable))
                .map(|_| planned.to_path_buf())
                .map_err(|stop| CopyStop {
                    why: format!("could not trash the existing target: {}", stop.why),
                    ..stop
                })
        }
        None => Err(CopyStop::failed(format!(
            "{} is already there, and it isn't known whether to keep or replace it, so both \
             were left as they are",
            planned.display()
        ))),
    }
}

/// Continue a stopped move (P2bn): finish the copy where it stopped. The
/// checked removal of the originals follows; ones already removed are fine,
/// since the check compares what's left with the copy.
fn resume_move(
    item: &journal::JobItem,
    target: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
    track: &mut Track,
    index: usize,
) -> Result<Moved, CopyStop> {
    let source = &item.source;
    if fs::symlink_metadata(source).is_err() {
        // It was moved, and the record hadn't caught up.
        return match fs::symlink_metadata(target) {
            Ok(_) => Ok(Moved::Renamed),
            Err(_) => Err(CopyStop::failed("the source is gone")),
        };
    }
    if matches!(
        item.state,
        journal::ItemState::Copied | journal::ItemState::Removing
    ) {
        return Ok(Moved::Copied);
    }
    if fs::symlink_metadata(target).is_err() && fs::rename(source, target).is_ok() {
        return Ok(Moved::Renamed);
    }
    track.begin(index, target);
    copy_tree_with(
        source,
        target,
        reporter,
        Scope::User,
        Scope::User,
        Some(cancellable),
        true,
    )
    .map_err(CopyStop::moved_line)?;
    if cancellable.is_cancelled() {
        return Err(CopyStop::cancelled(true));
    }
    Ok(Moved::Copied)
}

fn crosses_filesystems(error: &glib::Error) -> bool {
    error.matches(gio::IOErrorEnum::WouldRecurse) || error.matches(gio::IOErrorEnum::NotSupported)
}

fn make_folder(path: &Path, scope: Scope) -> Result<(), String> {
    make_folder_or(path, scope).map_err(|error| error.to_string())
}

fn make_folder_or(path: &Path, scope: Scope) -> Result<(), glib::Error> {
    gfile(path, scope).make_directory(gio::Cancellable::NONE)
}

#[derive(Debug)]
enum CreateFileError {
    /// A file, directory or symlink is already at the target. No existing
    /// object was truncated or followed.
    Exists,
    Create(String),
    /// The exclusive create succeeded, but closing its stream failed. The
    /// path is left exactly as it is.
    Close(String),
}

/// Create an empty file exclusively. `FileCreateFlags::NONE` is GIO's plain
/// `g_file_create`, which fails with `EXISTS` rather than opening or truncating
/// an existing object (including a dangling symlink).
fn create_empty_file(path: &Path, scope: Scope) -> Result<(), CreateFileError> {
    let stream = gfile(path, scope)
        .create(gio::FileCreateFlags::NONE, gio::Cancellable::NONE)
        .map_err(|error| {
            if error.matches(gio::IOErrorEnum::Exists) {
                CreateFileError::Exists
            } else {
                CreateFileError::Create(error.to_string())
            }
        })?;
    stream
        .close(gio::Cancellable::NONE)
        .map_err(|error| CreateFileError::Close(error.to_string()))
}

fn rename_item(src: &Path, dst: &Path, scope: Scope, target_scope: Scope) -> Result<(), String> {
    let Some(name) = dst.file_name() else {
        return Err("the new name has no file name".to_string());
    };

    // g_file_set_display_name() takes UTF-8. A new name from a command always
    // is; an undo of a rename back to a non-UTF-8 original name is not, so it
    // moves the file instead.
    match name.to_str() {
        Some(name) => gfile(src, scope)
            .set_display_name(name, gio::Cancellable::NONE)
            .map(|_| ())
            .map_err(|error| error.to_string()),
        None => gfile(src, scope)
            .move_(
                &gfile(dst, target_scope),
                gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
                gio::Cancellable::NONE,
                None,
            )
            .map_err(|error| error.to_string()),
    }
}

/// Put one item in the Trash: the main drive's, by a rename through GIO or
/// by a copy from another drive (P2bm, `home_trash`).
fn trash_path(
    path: &Path,
    scope: Scope,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> Result<(), CopyStop> {
    trash_routed(path, scope, reporter, cancellable).map(|_| ())
}

/// `trash_path`, returning the home trash entry when it was copied there.
fn trash_routed(
    path: &Path,
    scope: Scope,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> Result<Option<PathBuf>, CopyStop> {
    match home_trash::route(path, scope) {
        home_trash::Route::Home => home_trash::trash_to_home(path, reporter, cancellable).map(Some),
        home_trash::Route::Gio => gfile(path, scope)
            .trash(gio::Cancellable::NONE)
            .map(|()| None)
            .map_err(|error| CopyStop::failed(error.to_string())),
    }
}

fn is_empty_dir(path: &Path, scope: Scope) -> bool {
    if scope == Scope::User {
        return fs::read_dir(path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
    }
    gfile(path, scope)
        .enumerate_children(
            "standard::name",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// The trash, read directly (Trash Specification 1.0, section 5 and 6)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TrashEntry {
    files: PathBuf,
    dev: u64,
    ino: u64,
}

fn trash_and_record(
    path: &Path,
    scope: Scope,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> Result<Trashed, CopyStop> {
    let at = SystemTime::now();
    // A file with several names may be in the Trash under another one already.
    let id = fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.is_dir() || metadata.nlink() == 1)
        .as_ref()
        .map(file_id);
    // A copy into the home trash knows its entry; GIO's rename is found by
    // what it is, or by its `.trashinfo`.
    if let Some(entry) = trash_routed(path, scope, reporter, cancellable)? {
        return Ok(Trashed::at_entry(path, &entry, at));
    }
    let entry = id
        .and_then(|id| find_renamed(path, id))
        .or_else(|| find_trash_entry(path, at));
    Ok(Trashed {
        original: path.to_path_buf(),
        at,
        entry: entry.as_ref().map(|entry| entry.files.clone()),
        entry_dev: entry.as_ref().map(|entry| entry.dev),
        entry_ino: entry.as_ref().map(|entry| entry.ino),
    })
}

/// Put what is in the way of an item answered Replace in the Trash. When that
/// doesn't work the item goes no further, and `report` says why.
fn make_way(
    step: &Step,
    target: &Path,
    scope: Scope,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
    report: &mut Report,
) -> Option<Trashed> {
    match trash_and_record(target, scope, reporter, Some(cancellable)) {
        Ok(trashed) => return Some(trashed),
        Err(stop) if stop.cancelled => {
            report.cancelled = true;
            report.items.push(cancelled_result(step));
        }
        Err(stop) => {
            let why = format!("could not trash the existing target: {}", stop.why);
            report.items.push(failed_result(step, &why));
        }
    }
    reporter.item_finished();
    None
}

impl Trashed {
    fn at_entry(original: &Path, entry: &Path, at: SystemTime) -> Self {
        let id = fs::symlink_metadata(entry).ok().as_ref().map(file_id);
        Self {
            original: original.to_path_buf(),
            at,
            entry: Some(entry.to_path_buf()),
            entry_dev: id.map(|(dev, _)| dev),
            entry_ino: id.map(|(_, ino)| ino),
        }
    }
}

/// The names GIO gives an item in the Trash, in the order it tries them:
/// `a.tar.gz`, `a.2.tar.gz`, `a.3.tar.gz`… (`get_unique_filename`,
/// `glib/gio/glocalfile.c`).
fn gio_trash_names(name: &OsStr) -> impl Iterator<Item = OsString> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = name.as_bytes();
    let dot = bytes.iter().position(|byte| *byte == b'.');
    let (stem, rest) = bytes.split_at(dot.unwrap_or(bytes.len()));
    let numbered = (2..).map(move |number| {
        let mut candidate = OsStr::from_bytes(stem).to_os_string();
        candidate.push(format!(".{number}"));
        candidate.push(OsStr::from_bytes(rest));
        candidate
    });
    std::iter::once(name.to_os_string()).chain(numbered)
}

/// The entry in the home trash of an item GIO just renamed there: the one with
/// its name that is the same file. Reading every record in the Trash instead
/// made deleting many files slower with each one.
fn find_renamed(original: &Path, id: FileId) -> Option<TrashEntry> {
    let files = home_trash::home_trash().join("files");
    gio_trash_names(original.file_name()?)
        .map(|name| files.join(name))
        .map_while(|entry| {
            let metadata = fs::symlink_metadata(&entry).ok()?;
            Some((entry, file_id(&metadata)))
        })
        .find(|(_, found)| *found == id)
        .map(|(files, (dev, ino))| TrashEntry { files, dev, ino })
}

/// The home trash's entry for `original`, for a resumed delete whose item is
/// gone: it was renamed there before the record caught up.
fn trashed_entry(original: &Path) -> Option<PathBuf> {
    let trash = home_trash::home_trash();
    gio_trash_names(original.file_name()?)
        .map(|name| trash.join("files").join(name))
        .take_while(|entry| fs::symlink_metadata(entry).is_ok())
        .find(|entry| {
            trash_info_for(entry)
                .and_then(|info| fs::read_to_string(info).ok())
                .and_then(|text| trashinfo::parse(&text).ok())
                .is_some_and(|info| {
                    trashinfo::resolve_original(&trash, &trash, &info.path) == original
                })
        })
}

/// Find the `.trashinfo` whose `Path` is `original` and whose
/// `DeletionDate` is within Nautilus's two-second epsilon of `at`.
fn find_trash_entry(original: &Path, at: SystemTime) -> Option<TrashEntry> {
    let wanted = unix_seconds(at);
    let home_trash = glib::user_data_dir().join("Trash");
    let mut best: Option<(SystemTime, TrashEntry)> = None;

    for trash in trash_dirs(original) {
        let info_dir = trash.join("info");
        let files_dir = trash.join("files");
        let Ok(entries) = fs::read_dir(&info_dir) else {
            continue;
        };

        for entry in entries.flatten() {
            let info_path = entry.path();
            if info_path.extension().and_then(OsStr::to_str) != Some("trashinfo") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&info_path) else {
                continue;
            };
            let Ok(parsed) = trashinfo::parse(&text) else {
                continue;
            };
            let parsed_path = trashinfo::resolve_original(&trash, &home_trash, &parsed.path);
            if parsed_path != original {
                continue;
            }
            let Some(deletion) = parsed.deletion_date.to_unix() else {
                continue;
            };
            if (deletion - wanted).abs() > TRASH_TIME_EPSILON_SECS {
                continue;
            }

            let Some(name) = info_path.file_stem() else {
                continue;
            };
            let files_path = files_dir.join(name);
            let Ok(files_metadata) = fs::symlink_metadata(&files_path) else {
                continue;
            };
            let modified = fs::metadata(&info_path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(UNIX_EPOCH);

            if best
                .as_ref()
                .is_none_or(|(best_time, _)| modified > *best_time)
            {
                best = Some((
                    modified,
                    TrashEntry {
                        files: files_path,
                        dev: files_metadata.dev(),
                        ino: files_metadata.ino(),
                    },
                ));
            }
        }
    }

    best.map(|(_, entry)| entry)
}

/// Move a trashed item back, without overwriting, then drop its `.trashinfo`.
/// An item that came from another drive is copied back, checked, and only
/// then removed from the trash (P2bm).
fn restore_files(
    files: &Path,
    original: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> Result<(), CopyStop> {
    if fs::symlink_metadata(original).is_ok() {
        return Err(CopyStop::failed("the original path is taken"));
    }

    let info = trash_info_for(files)
        .ok_or_else(|| CopyStop::failed("the trash entry has no information file"))?;

    match rename_own(files, original) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_back(files, original, reporter, cancellable)?;
        }
        Err(error) => {
            return Err(CopyStop::failed(format!("could not move it back: {error}")));
        }
    }
    let _ = fs::remove_file(info);
    Ok(())
}

/// Copy a trash entry back to its drive, check the copy, then remove the
/// entry. A failed or cancelled copy removes its partial result and leaves
/// the entry in the trash.
fn copy_back(
    files: &Path,
    original: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> Result<(), CopyStop> {
    let copied = copy_tree(
        files,
        original,
        reporter,
        Scope::User,
        Scope::User,
        cancellable,
    )
    .and_then(
        |()| match cancellable.is_some_and(|cancellable| cancellable.is_cancelled()) {
            true => Err(CopyStop::cancelled(false)),
            false => Ok(()),
        },
    )
    .map(|()| durable::flush(original));
    if let Err(stop) = copied {
        let _ = home_trash::remove_copy(original);
        let why = format!(
            "could not copy it back, so it stays in the Trash: {}",
            stop.why
        );
        return Err(CopyStop {
            cancelled: stop.cancelled,
            ..CopyStop::failed(why)
        });
    }
    match home_trash::remove_after_copy(files, original) {
        Ok(()) => Ok(()),
        Err(home_trash::Removal::Mismatch(why)) => {
            let _ = home_trash::remove_copy(original);
            Err(CopyStop::failed(format!(
                "the copy didn't match the item in the Trash ({why}), so it stays in the Trash"
            )))
        }
        Err(home_trash::Removal::Partial(why)) => Err(CopyStop::failed(format!(
            "it was copied back, but part of it couldn't be removed from the Trash: {why}"
        ))),
    }
}

fn trash_info_for(files: &Path) -> Option<PathBuf> {
    let name = files.file_name()?;
    let trash = files.parent()?.parent()?;
    let mut info_name = name.to_os_string();
    info_name.push(".trashinfo");
    Some(trash.join("info").join(info_name))
}

/// The trash directories a path could have been trashed into: the home trash
/// and, for another mount, `$topdir/.Trash/$uid` or `$topdir/.Trash-$uid`.
fn trash_dirs(original: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![glib::user_data_dir().join("Trash")];
    let uid = current_uid();

    if let Some(top) = mount_top(original) {
        let shared = top.join(".Trash");
        if shared.is_dir()
            && fs::symlink_metadata(&shared).is_ok_and(|m| !m.file_type().is_symlink())
        {
            let user = shared.join(uid.to_string());
            if user.is_dir() {
                dirs.push(user);
            }
        }

        let per_user = top.join(format!(".Trash-{uid}"));
        if per_user.is_dir() {
            dirs.push(per_user);
        }
    }

    dirs
}

/// The top directory of the filesystem holding `path`.
fn mount_top(path: &Path) -> Option<PathBuf> {
    let probe = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()?.to_path_buf()
    };

    if let Ok(mount) = gio::File::for_path(&probe).find_enclosing_mount(gio::Cancellable::NONE)
        && let Some(root) = mount.root().path()
    {
        return Some(root);
    }

    // The local VFS is not always available; fall back to comparing device
    // numbers up the tree.
    let mut current = probe;
    let device = fs::metadata(&current).ok()?.dev();

    while let Some(parent) = current.parent() {
        match fs::metadata(parent) {
            Ok(metadata) if metadata.dev() == device => current = parent.to_path_buf(),
            _ => break,
        }
    }

    Some(current)
}

fn current_uid() -> u32 {
    fs::metadata("/proc/self")
        .ok()
        .map(|metadata| metadata.uid())
        .or_else(|| {
            fs::metadata(glib::home_dir())
                .ok()
                .map(|metadata| metadata.uid())
        })
        .unwrap_or(0)
}

fn unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Report helpers
// ---------------------------------------------------------------------------

fn result(step: &Step, target: Option<PathBuf>, outcome: ItemOutcome) -> ItemResult {
    ItemResult {
        action: step.action,
        source: step
            .source
            .clone()
            .or_else(|| step.target.clone())
            .unwrap_or_default(),
        target,
        trash: step.trash.clone(),
        outcome,
    }
}

fn done_result(step: &Step, target: Option<PathBuf>) -> ItemResult {
    result(step, target, ItemOutcome::Done)
}

fn failed_result(step: &Step, reason: &str) -> ItemResult {
    result(
        step,
        step.target.clone(),
        ItemOutcome::Failed(reason.to_string()),
    )
}

fn cancelled_result(step: &Step) -> ItemResult {
    result(step, step.target.clone(), ItemOutcome::Cancelled)
}

// ---------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------

fn log_event(message: &str) {
    #[cfg(test)]
    {
        if let Ok(mut lines) = log_capture().lock() {
            lines.push(message.to_string());
        }
    }

    if !std::env::var("GIMBAL_LOG").is_ok_and(|value| value == "1") {
        return;
    }

    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    let elapsed = start.elapsed();
    eprintln!(
        "[gimbal {}.{:03}] fileops: {message}",
        elapsed.as_secs(),
        elapsed.subsec_millis()
    );
}

#[cfg(test)]
fn log_capture() -> &'static std::sync::Mutex<Vec<String>> {
    static LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    &LINES
}

/// The log lines this test process produced, for the P2bi leak test.
#[cfg(test)]
pub(crate) fn captured_log() -> Vec<String> {
    log_capture()
        .lock()
        .map(|lines| lines.clone())
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) fn clear_captured_log() {
    if let Ok(mut lines) = log_capture().lock() {
        lines.clear();
    }
}
