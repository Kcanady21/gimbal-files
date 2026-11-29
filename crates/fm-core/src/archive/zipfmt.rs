// SPDX-License-Identifier: GPL-3.0-or-later
//! ZIP, through the `zip` crate.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::create::{Item, ItemKind};
use super::index::RawEntry;
use super::limit::check_count;
use super::path::{self, NameRules};
use super::source::{self, Format, Reporter, Want};
use super::{ArchiveError, ArchiveLimits, CompressionLevel, CreateOptions, EntryKind};

pub(crate) const FORMAT: ZipFormat = ZipFormat;

pub(crate) struct ZipFormat;

impl Format for ZipFormat {
    fn read_index(
        &self,
        file: &mut File,
        limits: &ArchiveLimits,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<RawEntry>, ArchiveError> {
        file.seek(SeekFrom::Start(0))
            .map_err(|error| ArchiveError::io("rewind the zip archive", error))?;
        let mut archive = ZipArchive::new(file).map_err(read_error)?;
        check_count(limits, archive.len())?;
        let metadata = archive.metadata();
        let mut entries = Vec::with_capacity(archive.len());

        for index in 0..archive.len() {
            if cancel() {
                return Err(ArchiveError::Cancelled);
            }
            let entry = metadata.entry(index).map_err(read_error)?;
            let kind = if entry.is_dir() {
                EntryKind::Folder
            } else if entry.is_symlink() {
                EntryKind::Symlink
            } else {
                EntryKind::File
            };
            let placement = path::place(entry.name_raw(), NameRules::WindowsLike);
            let link_target = if kind == EntryKind::Symlink && !entry.encrypted() {
                symlink_target(&mut archive, index)?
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
                modified: entry.last_modified().map(system_time),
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
        file: File,
        want: &Want,
        cancel: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(u32, &mut dyn Read) -> Result<(), ArchiveError>,
    ) -> Result<(), ArchiveError> {
        if want.is_empty() {
            return Ok(());
        }
        let mut archive = ZipArchive::new(file).map_err(read_error)?;
        for index in 0..archive.len() {
            let ordinal = index as u32;
            if !want.contains(ordinal) {
                continue;
            }
            if cancel() {
                return Err(ArchiveError::Cancelled);
            }
            let mut entry = archive.by_index(index).map_err(|error| {
                if matches!(error, ZipError::UnsupportedArchive(message) if message.contains("password"))
                {
                    ArchiveError::Encrypted {
                        entry: OsString::from(format!("entry {}", index + 1)),
                    }
                } else {
                    read_error(error)
                }
            })?;
            sink(ordinal, &mut entry)?;
        }
        Ok(())
    }
}

/// Reads a zip symlink's target, which the crate stores as the entry's data.
fn symlink_target<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
) -> Result<Option<OsString>, ArchiveError> {
    const LIMIT: u64 = 4096;
    let mut entry = archive.by_index(index).map_err(read_error)?;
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

fn read_error(error: ZipError) -> ArchiveError {
    match error {
        ZipError::Io(error) => ArchiveError::io("read the zip archive", error),
        ZipError::InvalidArchive(reason) => ArchiveError::damaged(reason),
        ZipError::UnsupportedArchive(reason) => ArchiveError::damaged(reason),
        ZipError::FileNotFound => {
            ArchiveError::damaged("its index names an entry its data does not hold")
        }
        ZipError::InvalidPassword => ArchiveError::Encrypted {
            entry: OsString::new(),
        },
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

fn write_error(error: ZipError) -> ArchiveError {
    match error {
        ZipError::Io(error) => ArchiveError::io("write the zip archive", error),
        other => ArchiveError::damaged(other.to_string()),
    }
}

fn system_time(date: zip::DateTime) -> SystemTime {
    let year = i64::from(date.year());
    let days = days_from_civil(year, u32::from(date.month()), u32::from(date.day()));
    let seconds = days * 86_400
        + i64::from(date.hour()) * 3600
        + i64::from(date.minute()) * 60
        + i64::from(date.second());
    if seconds >= 0 {
        UNIX_EPOCH + Duration::from_secs(seconds as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs())
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (year + i64::from(month <= 2), month as u32, day as u32)
}

/// ZIP stores DOS time: no zone, two-second resolution. Gimbal reads and
/// writes it as UTC.
fn zip_time(time: SystemTime) -> Option<zip::DateTime> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    if !(1980..=2107).contains(&year) {
        return None;
    }
    zip::DateTime::from_date_and_time(
        year as u16,
        month as u8,
        day as u8,
        (rest / 3600) as u8,
        ((rest % 3600) / 60) as u8,
        (rest % 60) as u8,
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
