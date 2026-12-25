// SPDX-License-Identifier: GPL-3.0-or-later
//! ZIP, through the `zip` crate.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zip::read::ZipFileEntry;
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipReadOptions, ZipWriter};

use super::create::{Item, ItemKind};
use super::index::RawEntry;
use super::limit::check_count;
use super::path::{self, NameRules};
use super::source::{self, Format, Reporter, Want};
use super::{ArchiveError, CompressionLevel, CreateOptions, EntryKind, Password, ReadOptions};

pub(crate) const FORMAT: ZipFormat = ZipFormat;

pub(crate) struct ZipFormat;

impl Format for ZipFormat {
    fn read_index(
        &self,
        path: &Path,
        file: &mut File,
        options: &ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<RawEntry>, ArchiveError> {
        file.seek(SeekFrom::Start(0))
            .map_err(|error| ArchiveError::io("rewind the zip archive", error))?;
        let mut archive = ZipArchive::new(file).map_err(|error| read_error(path, false, error))?;
        check_count(&options.limits, archive.len())?;
        let metadata = archive.metadata();
        let mut entries = Vec::with_capacity(archive.len());

        for index in 0..archive.len() {
            if cancel() {
                return Err(ArchiveError::Cancelled);
            }
            let entry = metadata
                .entry(index)
                .map_err(|error| read_error(path, options.has_password(), error))?;
            let kind = if entry.is_dir() {
                EntryKind::Folder
            } else if entry.is_symlink() {
                EntryKind::Symlink
            } else {
                EntryKind::File
            };
            let placement = path::place(&stored_name(&entry)?, NameRules::WindowsLike);
            let link_target = if kind == EntryKind::Symlink && !entry.encrypted() {
                symlink_target(path, &mut archive, index)?
            } else {
                None
            };
            entries.push(RawEntry {
                placement,
                kind,
                link_target,
                size: if kind == EntryKind::File {
                    entry.size()
                } else {
                    0
                },
                packed_size: (kind == EntryKind::File).then(|| entry.compressed_size()),
                modified: entry.last_modified().and_then(system_time),
                unix_mode: entry.unix_mode().map(|mode| mode & 0o777),
                encrypted: entry.encrypted(),
                #[allow(deprecated)]
                unsupported: match entry.compression() {
                    CompressionMethod::Unsupported(id) => Some(format!("method {id}")),
                    _ => None,
                },
                ordinal: index as u32,
            });
        }
        Ok(entries)
    }

    fn for_each(
        &self,
        path: &Path,
        file: File,
        want: &Want,
        options: &ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(u32, &mut dyn Read) -> Result<(), ArchiveError>,
    ) -> Result<(), ArchiveError> {
        if want.is_empty() {
            return Ok(());
        }
        let mut archive = ZipArchive::new(file)
            .map_err(|error| read_error(path, options.has_password(), error))?;
        let metadata = archive.metadata();
        for index in 0..archive.len() {
            let ordinal = index as u32;
            if !want.contains(ordinal) {
                continue;
            }
            if cancel() {
                return Err(ArchiveError::Cancelled);
            }
            let encrypted = metadata
                .entry(index)
                .map_err(|error| read_error(path, options.has_password(), error))?
                .encrypted();
            if encrypted && !options.has_password() {
                return Err(ArchiveError::PasswordNeeded {
                    archive: path.to_path_buf(),
                });
            }
            // A password given for a plain entry would make the crate treat
            // the bytes as ZipCrypto, so only encrypted entries get one.
            let password = if encrypted {
                options.password.map(Password::as_bytes)
            } else {
                None
            };
            let mut entry = archive
                .by_index_with_options(index, ZipReadOptions::new().password(password))
                .map_err(|error| read_error(path, options.has_password(), error))?;
            match sink(ordinal, &mut entry) {
                Ok(()) => {}
                // A ZipCrypto wrong password is not always caught by its one
                // check byte. The entry then fails its CRC or decoder; that is
                // a wrong password or a damaged archive, never a success.
                Err(ArchiveError::Damaged { .. }) if encrypted && options.has_password() => {
                    return Err(ArchiveError::WrongPassword {
                        maybe_damaged: true,
                    });
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// The entry's name as bytes. A name that says it's UTF-8, or simply is, stays
/// as it is stored. Any other one was written in an old code page, as Windows
/// Explorer does; the zip crate reads it as code page 437, whose accented
/// letters most Western code pages share.
fn stored_name(entry: &ZipFileEntry<'_>) -> Result<Vec<u8>, ArchiveError> {
    // The language encoding flag (EFS), general purpose bit 11.
    const NAME_IS_UTF8: u16 = 1 << 11;
    let raw = entry.name_raw();
    if entry.flags().as_u16() & NAME_IS_UTF8 != 0 || std::str::from_utf8(raw).is_ok() {
        return Ok(raw.to_vec());
    }
    let name = entry.name().map_err(|error| {
        ArchiveError::damaged(format!("an entry's name could not be read ({error})"))
    })?;
    Ok(name.into_owned().into_bytes())
}

/// Reads a zip symlink's target, which the crate stores as the entry's data.
fn symlink_target<R: Read + Seek>(
    path: &Path,
    archive: &mut ZipArchive<R>,
    index: usize,
) -> Result<Option<OsString>, ArchiveError> {
    const LIMIT: u64 = 4096;
    let mut entry = archive
        .by_index(index)
        .map_err(|error| read_error(path, false, error))?;
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            ArchiveError::damaged(format!("a link target could not be read ({error})"))
        })?;
    if bytes.len() as u64 > LIMIT {
        return Ok(None);
    }
    Ok(Some(OsString::from_vec(bytes)))
}

fn read_error(path: &Path, password_used: bool, error: ZipError) -> ArchiveError {
    match error {
        ZipError::Io(error) => ArchiveError::io("read the zip archive", error),
        ZipError::InvalidArchive(reason) => ArchiveError::damaged(reason),
        ZipError::UnsupportedArchive(reason) if reason.contains("password") => {
            password_failure(path, password_used)
        }
        ZipError::UnsupportedArchive(reason) => ArchiveError::damaged(reason),
        ZipError::FileNotFound => {
            ArchiveError::damaged("its index names an entry its data does not hold")
        }
        ZipError::InvalidPassword => password_failure(path, password_used),
        ZipError::CompressionMethodNotSupported(id) => {
            ArchiveError::damaged(format!("compression method {id} is not supported"))
        }
        ZipError::DecompressedSizeLimitExceeded { .. } => ArchiveError::Limit {
            reason: "the archive's own size limit was exceeded".to_string(),
        },
        ZipError::DecompressedSizeUnknown => {
            ArchiveError::damaged("an entry does not state its unpacked size")
        }
        other => ArchiveError::damaged(other.to_string()),
    }
}

fn password_failure(path: &Path, password_used: bool) -> ArchiveError {
    if password_used {
        ArchiveError::WrongPassword {
            maybe_damaged: false,
        }
    } else {
        ArchiveError::PasswordNeeded {
            archive: path.to_path_buf(),
        }
    }
}

fn write_error(error: ZipError) -> ArchiveError {
    match error {
        ZipError::Io(error) => ArchiveError::io("write the zip archive", error),
        other => ArchiveError::damaged(other.to_string()),
    }
}

/// ZIP stores DOS time: the local wall clock, with no zone and two-second
/// resolution. Info-ZIP, Windows, 7-Zip and file-roller all write it that way,
/// so Gimbal reads and writes it as local time too. (P2bg review: A1 used UTC,
/// which put every zip made elsewhere off by the zone's offset, five hours on
/// Kyle's desktop, in the list, Properties and extracted files' times.)
fn system_time(date: zip::DateTime) -> Option<SystemTime> {
    let local = glib::DateTime::from_local(
        i32::from(date.year()),
        i32::from(date.month()),
        i32::from(date.day()),
        i32::from(date.hour()),
        i32::from(date.minute()),
        f64::from(date.second()),
    )
    .ok()?;
    let seconds = local.to_unix();
    Some(if seconds >= 0 {
        UNIX_EPOCH + Duration::from_secs(seconds as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs())
    })
}

/// The DOS time for `time` on the local wall clock; see [`system_time`].
fn zip_time(time: SystemTime) -> Option<zip::DateTime> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let local = glib::DateTime::from_unix_local(seconds).ok()?;
    let year = local.year();
    if !(1980..=2107).contains(&year) {
        return None;
    }
    zip::DateTime::from_date_and_time(
        year as u16,
        local.month() as u8,
        local.day_of_month() as u8,
        local.hour() as u8,
        local.minute() as u8,
        local.second() as u8,
    )
    .ok()
}

fn level(level: CompressionLevel) -> i64 {
    match level {
        CompressionLevel::Fast => 3,
        CompressionLevel::Default => 6,
        CompressionLevel::Best => 9,
    }
}

/// Writes a zip archive into `file`, which the caller has already created.
pub(crate) fn write<'a>(
    file: File,
    items: &[Item],
    settings: &CreateOptions,
    cancel: &dyn Fn() -> bool,
    reporter: &mut Reporter<'a>,
) -> Result<(), ArchiveError> {
    let mut zip = ZipWriter::new(file).set_auto_large_file();

    for item in items {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        reporter.current(&item.rel);
        let name = item.name_bytes();
        let dir_name;
        let options = match item.kind {
            ItemKind::Folder => {
                dir_name = item.directory_name_bytes();
                SimpleFileOptions::default()
                    .name(&dir_name)
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(item.mode)
            }
            ItemKind::File => {
                let mut options = SimpleFileOptions::default()
                    .name(&name)
                    .compression_method(CompressionMethod::Deflated)
                    .compression_level(Some(level(settings.level)))
                    .unix_permissions(item.mode)
                    .large_file(item.size >= u64::from(u32::MAX));
                if let Some(time) = item.modified.and_then(zip_time) {
                    options = options.last_modified_time(time);
                }
                options
            }
            ItemKind::Symlink => {
                let mut options = SimpleFileOptions::default()
                    .name(&name)
                    .compression_method(CompressionMethod::Stored)
                    .external_attributes(0o120_777u32 << 16);
                if let Some(time) = item.modified.and_then(zip_time) {
                    options = options.last_modified_time(time);
                }
                options
            }
        };
        zip.start_file_with_options(options).map_err(write_error)?;

        match item.kind {
            ItemKind::Folder => {}
            ItemKind::File => {
                let source = File::open(&item.path)
                    .map_err(|error| ArchiveError::io("open the file being archived", error))?;
                let mut reader = source::CountingReader::new(source, cancel, reporter);
                io::copy(&mut reader, &mut zip).map_err(|error| {
                    if cancel() {
                        ArchiveError::Cancelled
                    } else {
                        ArchiveError::io("write the zip archive", error)
                    }
                })?;
                if reader.done != item.size {
                    return Err(ArchiveError::SourceChanged {
                        path: item.path.clone(),
                    });
                }
            }
            ItemKind::Symlink => {
                let target = item
                    .link_target
                    .as_ref()
                    .ok_or_else(|| ArchiveError::damaged("a symbolic link lost its target"))?;
                zip.write_all(target.as_bytes()).map_err(|error| {
                    if cancel() {
                        ArchiveError::Cancelled
                    } else {
                        ArchiveError::io("write the zip archive", error)
                    }
                })?;
            }
        }
        reporter.entry_done();
    }

    zip.finish().map_err(write_error)?;
    Ok(())
}
