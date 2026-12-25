// SPDX-License-Identifier: GPL-3.0-or-later
//! Archives (zip, tar and 7z) as folders.
//!
//! [`ArchiveKind::detect`] says whether a file is one Gimbal reads. [`list`]
//! reads an archive's table of contents into an [`ArchiveIndex`], whose
//! [`ArchiveIndex::children`] hands out one folder at a time. [`extract`]
//! writes chosen entries into a folder, [`read_entry`] streams one file's
//! bytes, and [`create`] packs a selection into a new archive.
//!
//! Every function here blocks and calls back only through its `cancel` and
//! `progress` closures, so a UI runs them on a worker thread. Nothing in this
//! module needs GTK or a main loop.
//!
//! # Safety rules
//!
//! - An entry name is untrusted. An absolute name, a `..` climb, a drive
//!   letter or a NUL byte is kept in the index under its raw name, as a child
//!   of the archive's root, with `unsafe_path` set; [`extract`] and
//!   [`read_entry`] refuse it.
//! - Extraction never writes outside its target folder. No symlink, device,
//!   FIFO or hard link is ever created from an archive: those entries are
//!   listed and skipped.
//! - [`ArchiveLimits`] bound the entry count, the bytes unpacked and the
//!   compression ratio of one operation, which is what stops a "zip bomb".
//! - An encrypted entry is listed, and read only with a password supplied
//!   through [`ReadOptions`]. Without one it is refused with
//!   [`ArchiveError::PasswordNeeded`]; a wrong one is
//!   [`ArchiveError::WrongPassword`].

mod create;
mod detect;
mod extract;
mod index;
mod limit;
mod password;
mod path;
mod sevenzfmt;
mod source;
mod stats;
mod tarfmt;
mod zipfmt;

#[cfg(test)]
mod tests;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

pub use create::{
    CompressionLevel, CreateOptions, CreateReport, SkippedSource, create, free_archive_name,
    free_folder_name,
};
pub use extract::{
    ConflictChoice, ConflictPolicy, ExtractReport, ItemOutcome, Outcome, SkipReason, extract,
    extract_from_index, extract_one, extract_one_from_index,
};
pub use password::{ArchiveKey, Password, PasswordProblem, PasswordStore, ReadOptions};
use source::{Pump, Want};
pub use stats::{Totals, archive_totals, folder_totals};

/// How often extraction and creation report progress at most.
pub const PROGRESS_INTERVAL_MS: u64 = 250;

/// The path of an archive's root folder, which [`ArchiveIndex::children`]
/// and [`extract`] both take for "the whole archive".
pub const ROOT: &str = "";

/// The kinds of archive Gimbal reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveKind {
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    SevenZ,
}

/// What an entry in an archive is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Folder,
    /// A symbolic link whose target is in [`Entry::link_target`] where the
    /// format records it. It is listed, never created.
    Symlink,
    /// A device or FIFO, or a tar's hard link to a file that isn't in it. It
    /// is listed, never created. Any other hard link is a [`EntryKind::File`].
    Other,
}

/// One entry of an archive, as [`list`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The path inside the archive: `/`-separated, with no leading `/` and
    /// no `.` or `..` components. For an entry with `unsafe_path` set this is
    /// the name exactly as the archive stores it.
    pub path: OsString,
    pub kind: EntryKind,
    /// Where a symbolic link points, when the format keeps that in its
    /// header (tar and zip). A 7z archive keeps it in the entry's data, so a
    /// 7z link is listed without its target.
    pub link_target: Option<OsString>,
    /// The size in bytes when unpacked. Zero for a folder.
    pub size: u64,
    /// The size in bytes inside the archive, where the format records one per
    /// entry (zip). `None` for a folder, a tar entry or a 7z entry.
    pub packed_size: Option<u64>,
    pub modified: Option<SystemTime>,
    /// The Unix permission bits where the archive has them.
    pub unix_mode: Option<u32>,
    /// The entry's data is encrypted. It can be listed but needs a password
    /// to be read.
    pub encrypted: bool,
    /// The stored name would not stay inside the target folder.
    pub unsafe_path: bool,
    /// A folder the archive never lists itself, added so that every entry
    /// has a parent. It has no data of its own.
    pub synthesised: bool,
    /// The compression method Gimbal can't read, when the entry uses one.
    pub unsupported: Option<String>,
    /// The entry's position in the archive's own order, for the format
    /// backends. A synthesised folder has none.
    pub(crate) ordinal: u32,
}

impl Entry {
    /// The last component of [`Entry::path`]. For an unsafe entry, the whole
    /// stored name, so that `../evil` doesn't read as a file called `evil`.
    pub fn name(&self) -> &OsStr {
        path::display_name(&self.path, self.unsafe_path)
    }

    pub fn is_folder(&self) -> bool {
        self.kind == EntryKind::Folder
    }

    /// The one sentence a row shows beside an entry whose stored path is
    /// unsafe, whose bytes are encrypted, or whose compression method A1
    /// cannot read. A2's rows, the preview pane and archive search results
    /// all show this text.
    pub fn warning(&self) -> Option<String> {
        if self.unsafe_path {
            return Some("This stored name would write outside the archive.".to_string());
        }
        if self.encrypted {
            return Some("This entry is password-protected.".to_string());
        }
        if let Some(method) = &self.unsupported {
            return Some(format!(
                "This entry uses a compression method Gimbal can't read ({method})."
            ));
        }
        None
    }

    /// Whether [`extract`] would write this entry's data with no password.
    pub fn is_readable_file(&self) -> bool {
        self.is_file_data() && !self.encrypted
    }

    /// Whether this entry holds file data at all (it is a safe file with a
    /// method Gimbal reads), whether or not it is encrypted.
    pub fn is_file_data(&self) -> bool {
        self.kind == EntryKind::File && !self.unsafe_path && self.unsupported.is_none()
    }
}

/// An archive's table of contents.
///
/// The entries are stored folder by folder, so [`ArchiveIndex::children`]
/// costs only what its folder holds, never a scan of the archive.
#[derive(Debug, Clone)]
pub struct ArchiveIndex {
    kind: ArchiveKind,
    /// Every entry, folder by folder: each folder's children sit together,
    /// sorted by name. Synthesised folders are among them.
    entries: Vec<Entry>,
    /// Each folder's path and where its children start in `entries`.
    children: index::Children,
    /// Each path and the first entry that has it. Archives may repeat a name.
    by_path: index::ByPath,
}

/// The limits on one read of an archive.
///
/// They stop a small, hostile archive from using unbounded memory, disk or
/// time. The defaults are documented in `docs/notes/P2ay.md`; raise them for
/// a user who asks, never lower them for an archive you don't trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// The most entries one archive may hold. Listing stops with an error
    /// past it. Default 250,000.
    pub max_entries: usize,
    /// The most bytes one operation may unpack, across every entry. Default
    /// 64 GiB.
    pub max_total_bytes: u64,
    /// The most an entry may expand, as a multiple of its packed size, where
    /// the format records that (zip). Default 100.
    pub max_entry_ratio: u64,
    /// The most one operation may unpack, as a multiple of the whole archive
    /// file's size. Default 100.
    pub max_total_ratio: u64,
    /// The ratio limits only apply past this many unpacked bytes, for one
    /// entry and for the whole operation. Small text compresses far beyond
    /// 100 times (a 3 KB file of repeated lines is a few dozen bytes packed),
    /// and a bomb needs gigabytes to do harm. Default 64 MiB.
    pub ratio_floor: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        ArchiveLimits {
            max_entries: 250_000,
            max_total_bytes: 64 << 30,
            max_entry_ratio: 100,
            max_total_ratio: 100,
            ratio_floor: 64 << 20,
        }
    }
}

/// Why an archive couldn't be read, written or created.
///
/// [`Display`](fmt::Display) gives a plain-English sentence that the UI can
/// show as it is.
#[derive(Debug)]
pub enum ArchiveError {
    /// The file isn't an archive, or isn't one of the kinds Gimbal reads.
    NotAnArchive,
    /// The archive couldn't be decoded, or its data didn't match its
    /// checksum. `entry` names the entry when one was in progress.
    Damaged {
        entry: Option<OsString>,
        reason: String,
    },
    /// The archive, or one of its entries, is encrypted and this read had no
    /// password. `archive` is the file the user can unlock in the window.
    PasswordNeeded { archive: PathBuf },
    /// A password was supplied but it did not work. For ZipCrypto and 7z the
    /// same failure can mean the archive is damaged, because neither format
    /// carries a strong verifier.
    WrongPassword { maybe_damaged: bool },
    /// The entry's stored name would write outside the target folder.
    UnsafeEntry { entry: OsString },
    /// No entry of the archive has this path.
    NotFound { entry: OsString },
    /// The path names a folder, a link or another entry with no file data.
    NotAFile { entry: OsString },
    /// The entry uses a compression method Gimbal can't read.
    UnsupportedEntry { entry: OsString, method: String },
    /// Gimbal can't create this kind of archive.
    CannotCreate { kind: &'static str },
    /// A limit was reached. `reason` names the limit and what exceeded it.
    Limit { reason: String },
    /// A file that should not be overwritten is in the way.
    AlreadyExists { path: PathBuf },
    /// A source given to [`create`] isn't inside `base_dir`.
    NotInsideBase { path: PathBuf },
    /// A file changed while it was being archived.
    SourceChanged { path: PathBuf },
    /// A file couldn't be read or written. `action` says which.
    Io {
        action: String,
        source: Arc<io::Error>,
    },
    /// The `cancel` callback asked to stop.
    Cancelled,
}

impl ArchiveError {
    pub(crate) fn damaged(reason: impl fmt::Display) -> Self {
        ArchiveError::Damaged {
            entry: None,
            reason: reason.to_string(),
        }
    }

    pub(crate) fn io(action: impl fmt::Display, source: io::Error) -> Self {
        ArchiveError::Io {
            action: action.to_string(),
            source: Arc::new(source),
        }
    }

    /// Why this error should open the password dialog, when it should.
    pub fn password_problem(&self) -> Option<PasswordProblem> {
        match self {
            ArchiveError::PasswordNeeded { .. } => Some(PasswordProblem::Needed),
            ArchiveError::WrongPassword { maybe_damaged } => Some(PasswordProblem::Wrong {
                maybe_damaged: *maybe_damaged,
            }),
            _ => None,
        }
    }
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveError::NotAnArchive => {
                f.write_str("This file is not an archive, or it is in a format Gimbal can't read.")
            }
            ArchiveError::Damaged {
                entry: Some(entry),
                reason,
            } => {
                write!(f, "This archive is damaged ({}: {reason}).", quoted(entry))
            }
            ArchiveError::Damaged {
                entry: None,
                reason,
            } => {
                write!(f, "This archive is damaged ({reason}).")
            }
            ArchiveError::PasswordNeeded { archive } => {
                let name = archive.file_name().unwrap_or_else(|| archive.as_os_str());
                write!(f, "{} is password-protected.", quoted(name))
            }
            ArchiveError::WrongPassword {
                maybe_damaged: true,
            } => f.write_str("That password didn't work, or the archive is damaged."),
            ArchiveError::WrongPassword {
                maybe_damaged: false,
            } => f.write_str("That password didn't work."),
            ArchiveError::UnsafeEntry { entry } => write!(
                f,
                "{} is stored with a path outside the archive, so Gimbal did not extract it.",
                quoted(entry)
            ),
            ArchiveError::NotFound { entry } => {
                write!(f, "This archive has no entry {}.", quoted(entry))
            }
            ArchiveError::NotAFile { entry } => write!(f, "{} is not a file.", quoted(entry)),
            ArchiveError::UnsupportedEntry { entry, method } => write!(
                f,
                "{} uses a compression method Gimbal can't read ({method}).",
                quoted(entry)
            ),
            ArchiveError::CannotCreate { kind } => {
                write!(f, "Gimbal can't create {kind} archives.")
            }
            ArchiveError::Limit { reason } => write!(f, "Gimbal stopped: {reason}"),
            ArchiveError::AlreadyExists { path } => {
                write!(f, "{} already exists.", quoted(path.as_os_str()))
            }
            ArchiveError::NotInsideBase { path } => {
                write!(
                    f,
                    "{} isn't inside the folder being archived.",
                    quoted(path.as_os_str())
                )
            }
            ArchiveError::SourceChanged { path } => write!(
                f,
                "{} changed while it was being archived.",
                quoted(path.as_os_str())
            ),
            ArchiveError::Io { action, source } => write!(f, "Could not {action}: {source}"),
            ArchiveError::Cancelled => f.write_str("Cancelled."),
        }
    }
}

impl std::error::Error for ArchiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ArchiveError::Io { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

/// One progress update from [`extract`] or [`create`]. They fire at most once
/// per [`PROGRESS_INTERVAL_MS`], plus once at the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub entries_done: usize,
    pub entries_total: usize,
    pub bytes_done: u64,
    /// The total to unpack or pack where the archive or the files say it.
    pub bytes_total: Option<u64>,
    /// The entry or file in progress.
    pub current: OsString,
}

/// An entry name in double quotes, with bytes that aren't UTF-8 replaced.
pub(crate) fn quoted(text: &OsStr) -> String {
    format!("\"{}\"", text.to_string_lossy())
}

/// Reads `path`'s table of contents.
///
/// The kind comes from the file's own first bytes and name, through
/// [`ArchiveKind::detect`]. Nothing is unpacked. A folder the archive never
/// lists is added for every entry that needs one. A 7z whose file names are
/// encrypted needs `options.password`; a zip never does.
pub fn list(
    path: &Path,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
) -> Result<ArchiveIndex, ArchiveError> {
    let mut file = source::open(path)?;
    let kind = source::kind_of(path, &mut file)?;
    let raw = source::format_for(kind).read_index(path, &mut file, options, cancel)?;
    Ok(ArchiveIndex::build(kind, raw))
}

/// Streams the bytes of one file inside `path` to `sink`, and returns how
/// many were written.
///
/// `options.limits` apply to the entry. An encrypted entry without a password,
/// an unsafe entry or a non-file entry is an error and nothing is written.
pub fn read_entry(
    path: &Path,
    entry_path: impl AsRef<Path>,
    sink: &mut dyn io::Write,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
) -> Result<u64, ArchiveError> {
    let index = list(path, options, cancel)?;
    read_entry_from_index(path, &index, entry_path, sink, options, cancel)
}

/// [`read_entry`] with an index the caller already read from `path`; see
/// [`extract_from_index`].
pub fn read_entry_from_index(
    path: &Path,
    index: &ArchiveIndex,
    entry_path: impl AsRef<Path>,
    sink: &mut dyn io::Write,
    options: &ReadOptions<'_>,
    cancel: &dyn Fn() -> bool,
) -> Result<u64, ArchiveError> {
    let entry = index
        .entry(entry_path.as_ref())
        .ok_or_else(|| ArchiveError::NotFound {
            entry: entry_path.as_ref().as_os_str().to_os_string(),
        })?
        .clone();
    source::check_readable(&entry, path, options)?;

    let file = source::open(path)?;
    let archive_bytes = source::len_of(&file)?;
    let mut budget = limit::Budget::new(&options.limits, archive_bytes);
    budget.check_entry(&entry)?;
    budget.admit(entry.size)?;

    let mut pump = Pump::new(cancel, &mut budget, None);
    let mut written = None;
    source::format_for(index.kind()).for_each(
        path,
        file,
        &Want::one(entry.ordinal),
        options,
        cancel,
        &mut |_ordinal, reader| {
            written = Some(pump.transfer(reader, Some(&mut *sink), &entry)?);
            Ok(())
        },
    )?;
    pump.finish();
    written.ok_or_else(|| ArchiveError::damaged("its index and its data disagree"))
}

/// Splits `path` at the first component that `is_archive_file` calls an
/// archive file.
///
/// A location inside an archive is a plain [`PathBuf`] running through the
/// archive's own path: `/home/k/a.zip/docs/2024` splits into
/// `("/home/k/a.zip", "docs/2024")`. The archive's root splits into
/// `("/home/k/a.zip", "")`. The callback is passed every prefix from the root
/// in order, so the split stays pure and a test can answer without a
/// filesystem.
///
/// The walk stops at the first archive. A zip inside a zip is therefore the
/// remaining inner path, never a second location: A2 does not enter nested
/// archives.
pub fn split_location<F>(path: &Path, mut is_archive_file: F) -> Option<(PathBuf, PathBuf)>
where
    F: FnMut(&Path) -> bool,
{
    let mut archive = PathBuf::new();
    let mut components = path.components();
    while let Some(component) = components.next() {
        archive.push(component.as_os_str());
        if is_archive_file(&archive) {
            let inner = components.map(|part| part.as_os_str()).collect();
            return Some((archive, inner));
        }
    }
    None
}

/// The filesystem wrapper for [`split_location`]: the first component that is
/// a regular file, archive or not.
///
/// The view uses this rather than [`locate`] so a damaged archive that was
/// open keeps its archive error state instead of falling through to GIO's
/// "not a folder". [`locate`] is the strict answer used when deciding whether
/// a path may be entered.
pub fn split_path(path: &Path) -> Option<(PathBuf, PathBuf)> {
    // `metadata` follows a symlink, so a link to an archive counts like the
    // archive itself (the bytes are read through the link either way).
    split_location(path, |candidate| {
        std::fs::metadata(candidate).is_ok_and(|metadata| metadata.file_type().is_file())
    })
}

/// The filesystem wrapper for [`split_location`]: the first component that is
/// an archive Gimbal reads, by name and first bytes.
pub fn locate(path: &Path) -> Option<(PathBuf, PathBuf)> {
    split_location(path, is_archive_file)
}

/// Whether `path` is a regular file whose name and first bytes say Gimbal can
/// read it as an archive.
///
/// Following A1's rule, the name alone never decides. A `.zip` that does not
/// start with zip bytes, and a `.rar`, are not archives Gimbal browses.
pub fn is_archive_file(path: &Path) -> bool {
    // Follow a symlink: `~/link.zip` pointing at a zip is browsed like it.
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_file() {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut probe = [0u8; 512];
    let mut filled = 0;
    while filled < probe.len() {
        match file.read(&mut probe[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    ArchiveKind::detect(path, &probe[..filled]).is_some()
}

/// The content types a double-click opens as a folder: plain archives only,
/// matched exactly.
///
/// A `.docx`, `.xlsx`, `.odt`, `.epub` or `.jar` is a zip inside, and
/// shared-mime-info makes those types sub-classes of `application/zip`, so
/// `g_content_type_is_a(type, "application/zip")` would be true for them too.
/// Those are documents that belong to their own app (P2bq).
const FOLDER_TYPES: &[&str] = &[
    "application/zip",
    "application/x-zip-compressed",
    "application/x-7z-compressed",
    "application/x-tar",
    "application/x-gtar",
    "application/x-ustar",
    "application/x-compressed-tar",
    "application/x-bzip-compressed-tar",
    "application/x-bzip1-compressed-tar",
    "application/x-bzip2-compressed-tar",
    "application/x-xz-compressed-tar",
    "application/x-zstd-compressed-tar",
];

/// What the name alone says about a file whose bytes are an archive: no
/// type GIO knows (`application/octet-stream`, or nothing), a plain archive
/// type, or some other type such as a document.
pub fn browse_on_open(name_type: &str, has_default_app: bool) -> bool {
    if name_type.is_empty() || name_type == "application/octet-stream" {
        return true;
    }
    FOLDER_TYPES.contains(&name_type) || !has_default_app
}

/// Whether opening `path` (double-click, Enter, `file.open`) should enter it
/// as a folder rather than launch its default app.
///
/// The bytes must be an archive Gimbal reads ([`is_archive_file`]), and the
/// type the name gives must be a plain archive, or unknown. A zip-based
/// document such as a `.docx` launches its app; with no app for its type it
/// is entered instead, so the double-click still does something. Extract,
/// Properties and typed paths keep using [`is_archive_file`], so such a file
/// can still be looked into on purpose.
pub fn opens_as_folder(path: &Path) -> bool {
    opens_as_folder_with(path, |content_type| {
        gio::AppInfo::default_for_type(content_type, false).is_some()
    })
}

/// [`opens_as_folder`] with the default-app lookup passed in, for tests.
pub fn opens_as_folder_with(path: &Path, has_default_app: impl Fn(&str) -> bool) -> bool {
    if !is_archive_file(path) {
        return false;
    }
    let name_type = name_content_type(path);
    browse_on_open(&name_type, has_default_app(&name_type))
}

/// The content type GIO guesses from the file name alone, with no read.
pub fn name_content_type(path: &Path) -> String {
    let name = path.file_name().map(Path::new).unwrap_or(path);
    gio::content_type_guess(Some(name), None).0.to_string()
}
