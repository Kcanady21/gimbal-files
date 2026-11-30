// SPDX-License-Identifier: GPL-3.0-or-later
//! 7z, through the `sevenz-rust2` crate.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sevenz_rust2::encoder_options::{EncoderOptions, Lzma2Options};
use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderConfiguration, EncoderMethod,
    Error, Password as SevenZPassword,
};

use super::create::{Item, ItemKind};
use super::index::RawEntry;
use super::limit::check_count;
use super::path::{self, NameRules};
use super::source::{self, Format, Reporter, Want};
use super::{ArchiveError, CompressionLevel, CreateOptions, EntryKind, ReadOptions};

pub(crate) const FORMAT: SevenZFormat = SevenZFormat;

pub(crate) struct SevenZFormat;

impl Format for SevenZFormat {
    fn read_index(
        &self,
        path: &Path,
        file: &mut File,
        options: &ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<RawEntry>, ArchiveError> {
        file.seek(SeekFrom::Start(0))
            .map_err(|error| ArchiveError::io("rewind the 7z archive", error))?;
        let archive = Archive::read(file, &sevenz_password(options))
            .map_err(|error| read_error(path, options.has_password(), error))?;
        check_count(&options.limits, archive.files.len())?;

        let mut unsupported = vec![None::<String>; archive.files.len()];
        for (block_index, block) in archive.blocks.iter().enumerate() {
            let Some(method) = unsupported_method(block) else {
                continue;
            };
            let first = archive
                .stream_map
                .block_first_file_index
                .get(block_index)
                .copied()
                .unwrap_or(archive.files.len());
            let end = archive
                .stream_map
                .block_first_file_index
                .get(block_index + 1)
                .copied()
                .unwrap_or(archive.files.len())
                .min(archive.files.len());
            for (offset, slot) in unsupported[first..end].iter_mut().enumerate() {
                if archive.files[first + offset].has_stream {
                    *slot = Some(method.clone());
                }
            }
        }

        let mut entries = Vec::with_capacity(archive.files.len());
        for (index, entry) in archive.files.iter().enumerate() {
            if cancel() {
                return Err(ArchiveError::Cancelled);
            }
            let kind = if entry.is_directory {
                EntryKind::Folder
            } else if entry.is_anti_item {
                EntryKind::Other
            } else {
                EntryKind::File
            };
            let mode = if entry.has_windows_attributes && entry.windows_attributes & 0x8000 != 0 {
                Some((entry.windows_attributes >> 16) & 0o777)
            } else {
                None
            };
            entries.push(RawEntry {
                placement: path::place(entry.name.as_bytes(), NameRules::WindowsLike),
                kind,
                link_target: None,
                size: if kind == EntryKind::File {
                    entry.size
                } else {
                    0
                },
                packed_size: None,
                modified: entry
                    .has_last_modified_date
                    .then(|| system_time(entry.last_modified_date)),
                unix_mode: mode,
                encrypted: archive.is_file_encrypted(index),
                unsupported: unsupported[index].take(),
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
        let mut reader = ArchiveReader::new(file, sevenz_password(options))
            .map_err(|error| read_error(path, options.has_password(), error))?;
        reader.set_thread_count(1);

        let by_pointer: HashMap<usize, usize> = reader
            .archive()
            .files
            .iter()
            .enumerate()
            .map(|(index, entry)| (std::ptr::from_ref(entry) as usize, index))
            .collect();
        let encrypted: HashSet<usize> = (0..reader.archive().files.len())
            .filter(|&index| reader.archive().is_file_encrypted(index))
            .collect();

        let mut sink_error: Option<ArchiveError> = None;
        let result = reader.for_each_entries_with_decision(|entry, data| {
            if cancel() {
                return Err(Error::Other("cancelled".into()));
            }
            let pointer = std::ptr::from_ref(entry) as usize;
            let index = by_pointer.get(&pointer).copied();
            let wanted = index.is_some_and(|index| want.contains(index as u32));
            let entry_encrypted = index.is_some_and(|index| encrypted.contains(&index));

            if wanted {
                if let Err(error) = sink(index.unwrap() as u32, data) {
                    sink_error = Some(
                        if entry_encrypted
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
                    return Err(Error::Other("the entry could not be written".into()));
                }
            } else if let Err(error) = source::drain(data, cancel) {
                sink_error = Some(error);
                return Err(Error::Other("the entry could not be skipped".into()));
            }
            Ok(sevenz_rust2::EntryDecision::Continue)
        });

        match result {
            Ok(()) => {
                if let Some(error) = sink_error.take() {
                    return Err(error);
                }
                Ok(())
            }
            Err(error) => {
                if let Some(error) = sink_error.take() {
                    return Err(error);
                }
                if cancel() {
                    return Err(ArchiveError::Cancelled);
                }
                Err(map_error(path, options.has_password(), error))
            }
        }
    }
}

fn supported(id: &[u8]) -> bool {
    const FILTERS: [&[u8]; 10] = [
        EncoderMethod::ID_COPY,
        EncoderMethod::ID_LZMA,
        EncoderMethod::ID_LZMA2,
        EncoderMethod::ID_BCJ_X86,
        EncoderMethod::ID_BCJ_ARM,
        EncoderMethod::ID_BCJ_ARM64,
        EncoderMethod::ID_BCJ_ARM_THUMB,
        EncoderMethod::ID_BCJ_PPC,
        EncoderMethod::ID_BCJ_IA64,
        EncoderMethod::ID_BCJ_SPARC,
    ];
    let deltas: [&[u8]; 2] = [EncoderMethod::ID_BCJ_RISCV, EncoderMethod::ID_DELTA];
    id == EncoderMethod::ID_AES256_SHA256 || FILTERS.contains(&id) || deltas.contains(&id)
}

fn unsupported_method(block: &sevenz_rust2::Block) -> Option<String> {
    for coder in &block.coders {
        let id = coder.encoder_method_id();
        if supported(id) {
            continue;
        }
        return Some(
            EncoderMethod::by_id(id)
                .map(|method| method.name().to_string())
                .unwrap_or_else(|| format!("{id:?}")),
        );
    }
    None
}

fn system_time(time: sevenz_rust2::NtTime) -> SystemTime {
    const UNIX_EPOCH_FILE_TIME: u64 = 134_774 * 86_400 * 10_000_000;
    let file_time = u64::from(time);
    let duration = |ticks: u64| Duration::from_nanos(ticks.saturating_mul(100));
    if file_time >= UNIX_EPOCH_FILE_TIME {
        UNIX_EPOCH + duration(file_time - UNIX_EPOCH_FILE_TIME)
    } else {
        UNIX_EPOCH
            .checked_sub(duration(UNIX_EPOCH_FILE_TIME - file_time))
            .unwrap_or(UNIX_EPOCH)
    }
}

fn sevenz_password(options: &ReadOptions<'_>) -> SevenZPassword {
    match options.password {
        Some(password) => match password.as_str() {
            Some(text) => SevenZPassword::from(text),
            // 7z stores a password as UTF-16 text; the dialog always gives
            // UTF-8, so this is only for a store filled some other way.
            None => SevenZPassword::from(String::from_utf8_lossy(password.as_bytes()).as_ref()),
        },
        None => SevenZPassword::empty(),
    }
}

fn read_error(path: &Path, password_used: bool, error: Error) -> ArchiveError {
    match error {
        Error::PasswordRequired | Error::MaybeBadPassword(_) => {
            if password_used {
                ArchiveError::WrongPassword {
                    maybe_damaged: true,
                }
            } else {
                ArchiveError::PasswordNeeded {
                    archive: path.to_path_buf(),
                }
            }
        }
        Error::UnsupportedCompressionMethod(method) if method.contains("AES") => {
            if password_used {
                ArchiveError::WrongPassword {
                    maybe_damaged: true,
                }
            } else {
                ArchiveError::PasswordNeeded {
                    archive: path.to_path_buf(),
                }
            }
        }
        Error::Io(error, _) => ArchiveError::io("read the 7z archive", error),
        Error::FileOpen(error, _) => ArchiveError::io("open the 7z archive", error),
        Error::EntryLimitExceeded { max, actual } => ArchiveError::Limit {
            reason: format!("this 7z archive has {actual} entries, more than the limit of {max}"),
        },
        Error::TotalSizeLimitExceeded { max, actual } => ArchiveError::Limit {
            reason: format!(
                "this 7z archive would unpack {actual} bytes, more than the limit of {max}"
            ),
        },
        other => ArchiveError::damaged(other.to_string()),
    }
}

fn map_error(path: &Path, password_used: bool, error: Error) -> ArchiveError {
    read_error(path, password_used, error)
}

fn write_failed(error: Error, cancel: &dyn Fn() -> bool) -> ArchiveError {
    if cancel() {
        return ArchiveError::Cancelled;
    }
    match error {
        Error::Io(error, _) => ArchiveError::io("write the 7z archive", error),
        other => ArchiveError::damaged(other.to_string()),
    }
}

fn level(level: CompressionLevel) -> u32 {
    match level {
        CompressionLevel::Fast => 3,
        CompressionLevel::Default => 5,
        CompressionLevel::Best => 9,
    }
}

/// Writes a 7z archive into `file`, which the caller has already created.
pub(crate) fn write<'a>(
    file: File,
    items: &[Item],
    settings: &CreateOptions,
    cancel: &dyn Fn() -> bool,
    reporter: &mut Reporter<'a>,
) -> Result<(), ArchiveError> {
    let mut writer = ArchiveWriter::new(file).map_err(|error| write_failed(error, cancel))?;
    writer.set_content_methods(vec![
        EncoderConfiguration::new(EncoderMethod::LZMA2).with_options(EncoderOptions::Lzma2(
            Lzma2Options::from_level(level(settings.level)),
        )),
    ]);

    for item in items {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        reporter.current(&item.rel);
        let name = item.rel.to_string_lossy().into_owned();
        match item.kind {
            ItemKind::Folder => {
                let entry = ArchiveEntry::from_path(&item.path, name);
                writer
                    .push_archive_entry(entry, None::<File>)
                    .map_err(|error| write_failed(error, cancel))?;
            }
            ItemKind::File => {
                let entry = ArchiveEntry::from_path(&item.path, name);
                let source = File::open(&item.path)
                    .map_err(|error| ArchiveError::io("open the file being archived", error))?;
                let mut reader = source::CountingReader::new(source, cancel, reporter);
                writer
                    .push_archive_entry(entry, Some(&mut reader))
                    .map_err(|error| write_failed(error, cancel))?;
                if reader.done != item.size {
                    return Err(ArchiveError::SourceChanged {
                        path: item.path.clone(),
                    });
                }
            }
            // `collect` leaves symlinks out of a 7z selection; this arm is
            // here only so a future caller cannot slip one in.
            ItemKind::Symlink => {}
        }
        reporter.entry_done();
    }

    writer
        .finish()
        .map_err(|error| ArchiveError::io("finish the 7z archive", error))?;
    Ok(())
}
