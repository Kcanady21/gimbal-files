// SPDX-License-Identifier: GPL-3.0-or-later
//! TAR and its gzip, bzip2, xz and zstd wrappers.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use bzip2::read::MultiBzDecoder;
use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use lzma_rust2::{XzOptions, XzReader, XzWriter};
use ruzstd::decoding::StreamingDecoder;
use tar::{Archive, Builder, EntryType, Header};

use super::create::{Item, ItemKind};
use super::index::RawEntry;
use super::limit::check_count;
use super::path::{self, NameRules, Placement};
use super::source::{self, Format, Reporter, Want};
use super::{ArchiveError, ArchiveKind, CompressionLevel, CreateOptions, EntryKind, ReadOptions};

pub(crate) const TAR: TarFormat = TarFormat(ArchiveKind::Tar);
pub(crate) const TAR_GZ: TarFormat = TarFormat(ArchiveKind::TarGz);
pub(crate) const TAR_BZ2: TarFormat = TarFormat(ArchiveKind::TarBz2);
pub(crate) const TAR_XZ: TarFormat = TarFormat(ArchiveKind::TarXz);
pub(crate) const TAR_ZST: TarFormat = TarFormat(ArchiveKind::TarZst);

pub(crate) struct TarFormat(ArchiveKind);

impl Format for TarFormat {
    fn read_index(
        &self,
        _path: &Path,
        file: &mut File,
        options: &ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<RawEntry>, ArchiveError> {
        let file = source::rewind_clone(file)?;
        let reader = decoder(self.0, file)?;
        let mut archive = Archive::new(reader);
        let mut index = Vec::new();
        // Where the data of each file named so far is, and its size. A hard
        // link names a file that comes before it, as it was then.
        let mut files: HashMap<OsString, (u32, u64)> = HashMap::new();
        let archive_entries = archive
            .entries()
            .map_err(|error| read_error(error, cancel))?;

        for (ordinal, entry) in archive_entries.enumerate() {
            if cancel() {
                return Err(ArchiveError::Cancelled);
            }
            check_count(&options.limits, ordinal + 1)?;
            let mut entry = entry.map_err(|error| read_error(error, cancel))?;

            let stored = entry.path_bytes().into_owned();
            let header = entry.header();
            let placement = path::place(&stored, NameRules::SlashOnly);
            let linked = match (header.entry_type(), entry.link_name_bytes()) {
                (EntryType::Link, Some(name)) => match path::place(&name, NameRules::SlashOnly) {
                    Placement::Safe(name) => files.get(&name).copied(),
                    Placement::Unsafe(_) => None,
                },
                _ => None,
            };
            let kind = match header.entry_type() {
                _ if linked.is_some() => EntryKind::File,
                EntryType::Regular | EntryType::Continuous => EntryKind::File,
                EntryType::Directory => EntryKind::Folder,
                EntryType::Symlink => EntryKind::Symlink,
                _ => EntryKind::Other,
            };
            let link_target = entry
                .link_name_bytes()
                .filter(|_| linked.is_none())
                .map(|target| OsString::from_vec(target.into_owned()));
            let modified = header
                .mtime()
                .ok()
                .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds));
            let mode = header.mode().ok().map(|mode| mode & 0o777);
            let (data, size) = match linked {
                Some(linked) => linked,
                None if kind == EntryKind::File => (ordinal as u32, entry.size()),
                None => (ordinal as u32, 0),
            };
            if let Placement::Safe(name) = &placement {
                match kind {
                    EntryKind::File => files.insert(name.clone(), (data, size)),
                    _ => files.remove(name),
                };
            }
            index.push(RawEntry {
                placement,
                kind,
                link_target,
                size,
                packed_size: None,
                modified,
                unix_mode: mode,
                encrypted: false,
                unsupported: None,
                ordinal: data,
            });
            // A tar entry has to be read past (or decoded past) before the
            // next header; doing it here keeps cancellation honest.
            source::drain(&mut entry, cancel)?;
        }
        Ok(index)
    }

    fn for_each(
        &self,
        _path: &Path,
        file: File,
        want: &Want,
        _options: &ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(u32, &mut dyn Read) -> Result<(), ArchiveError>,
    ) -> Result<(), ArchiveError> {
        if want.is_empty() {
            return Ok(());
        }
        let reader = decoder(self.0, file)?;
        let mut archive = Archive::new(reader);
        let entries = archive
            .entries()
            .map_err(|error| read_error(error, cancel))?;
        for (ordinal, entry) in entries.enumerate() {
            if cancel() {
                return Err(ArchiveError::Cancelled);
            }
            let mut entry = entry.map_err(|error| read_error(error, cancel))?;
            let ordinal = ordinal as u32;
            if want.contains(ordinal) {
                sink(ordinal, &mut entry)?;
            } else {
                source::drain(&mut entry, cancel)?;
            }
        }
        Ok(())
    }
}

/// The decompressor for a tar wrapper, or the file itself.
fn decoder(kind: ArchiveKind, file: File) -> Result<Box<dyn Read>, ArchiveError> {
    Ok(match kind {
        ArchiveKind::Tar => Box::new(file),
        ArchiveKind::TarGz => Box::new(MultiGzDecoder::new(file)),
        // Multi: concatenated bzip2 streams (as pbzip2 writes them) read as one,
        // like the gzip path.
        ArchiveKind::TarBz2 => Box::new(MultiBzDecoder::new(file)),
        ArchiveKind::TarXz => Box::new(XzReader::new(file, true)),
        ArchiveKind::TarZst => Box::new(StreamingDecoder::new(file).map_err(|error| {
            ArchiveError::damaged(format!("the zstd stream could not be read ({error})"))
        })?),
        _ => {
            return Err(ArchiveError::damaged(
                "the tar format was given another kind of archive",
            ));
        }
    })
}

fn write_error(error: io::Error, cancel: &dyn Fn() -> bool) -> ArchiveError {
    if cancel() {
        return ArchiveError::Cancelled;
    }
    ArchiveError::io("write the tar archive", error)
}

fn read_error(error: io::Error, cancel: &dyn Fn() -> bool) -> ArchiveError {
    if cancel() {
        return ArchiveError::Cancelled;
    }
    ArchiveError::damaged(error.to_string())
}

fn gz_level(level: CompressionLevel) -> u32 {
    match level {
        CompressionLevel::Fast => 3,
        CompressionLevel::Default => 6,
        CompressionLevel::Best => 9,
    }
}

fn xz_level(level: CompressionLevel) -> u32 {
    match level {
        CompressionLevel::Fast => 3,
        CompressionLevel::Default => 6,
        CompressionLevel::Best => 9,
    }
}

/// Writes a compressed tar archive into `file`, which the caller created.
pub(crate) fn write<'a>(
    file: File,
    kind: ArchiveKind,
    items: &[Item],
    settings: &CreateOptions,
    cancel: &dyn Fn() -> bool,
    reporter: &mut Reporter<'a>,
) -> Result<(), ArchiveError> {
    match kind {
        ArchiveKind::TarGz => {
            let encoder = GzEncoder::new(file, Compression::new(gz_level(settings.level)));
            let builder = Builder::new(encoder);
            let encoder = write_entries(builder, items, cancel, reporter)?;
            encoder
                .finish()
                .map_err(|error| ArchiveError::io("finish the gzip stream", error))?;
        }
        ArchiveKind::TarXz => {
            let encoder = XzWriter::new(file, XzOptions::with_preset(xz_level(settings.level)))
                .map_err(|error| ArchiveError::io("start the xz stream", error))?;
            let builder = Builder::new(encoder);
            let encoder = write_entries(builder, items, cancel, reporter)?;
            encoder
                .finish()
                .map_err(|error| ArchiveError::io("finish the xz stream", error))?;
        }
        other => {
            return Err(ArchiveError::CannotCreate {
                kind: other.label(),
            });
        }
    }
    Ok(())
}

fn write_entries<W: io::Write>(
    mut builder: Builder<W>,
    items: &[Item],
    cancel: &dyn Fn() -> bool,
    reporter: &mut Reporter<'_>,
) -> Result<W, ArchiveError> {
    for item in items {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        reporter.current(&item.rel);
        let mut header = Header::new_gnu();
        header.set_mode(item.mode);
        if let Some(modified) = item.modified.and_then(|time| {
            time.duration_since(UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs())
        }) {
            header.set_mtime(modified);
        }

        match item.kind {
            ItemKind::Folder => {
                header.set_entry_type(EntryType::Directory);
                header.set_size(0);
                builder
                    .append_data(&mut header, &item.rel, io::empty())
                    .map_err(|error| write_error(error, cancel))?;
            }
            ItemKind::File => {
                header.set_entry_type(EntryType::Regular);
                header.set_size(item.size);
                let source = File::open(&item.path)
                    .map_err(|error| ArchiveError::io("open the file being archived", error))?;
                let mut reader = source::CountingReader::new(source, cancel, reporter);
                builder
                    .append_data(&mut header, &item.rel, (&mut reader).take(item.size))
                    .map_err(|error| write_error(error, cancel))?;
                if reader.done != item.size {
                    return Err(ArchiveError::SourceChanged {
                        path: item.path.clone(),
                    });
                }
            }
            ItemKind::Symlink => {
                header.set_entry_type(EntryType::Symlink);
                header.set_size(0);
                let target = item
                    .link_target
                    .as_ref()
                    .ok_or_else(|| ArchiveError::damaged("a symbolic link lost its target"))?;
                builder
                    .append_link(&mut header, &item.rel, target)
                    .map_err(|error| write_error(error, cancel))?;
            }
        }
        reporter.entry_done();
    }

    builder
        .into_inner()
        .map_err(|error| ArchiveError::io("finish the tar archive", error))
}
