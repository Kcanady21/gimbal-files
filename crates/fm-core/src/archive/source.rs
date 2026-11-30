// SPDX-License-Identifier: GPL-3.0-or-later
//! Opening an archive, choosing its format, and moving its bytes.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use super::index::RawEntry;
use super::limit::Budget;
use super::{
    ArchiveError, ArchiveKind, Entry, EntryKind, PROGRESS_INTERVAL_MS, Progress, ReadOptions,
    quoted,
};

/// What a format backend does for one archive.
pub(crate) trait Format {
    /// Reads the table of contents. Nothing is unpacked beyond what the
    /// format needs to reach its headers.
    fn read_index(
        &self,
        path: &Path,
        file: &mut File,
        options: &ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<RawEntry>, ArchiveError>;

    /// Streams the entries named by `want`, in the archive's own order.
    /// `sink` gets the entry's ordinal and a reader over its unpacked bytes.
    fn for_each(
        &self,
        path: &Path,
        file: File,
        want: &Want,
        options: &ReadOptions<'_>,
        cancel: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(u32, &mut dyn Read) -> Result<(), ArchiveError>,
    ) -> Result<(), ArchiveError>;
}

pub(crate) fn open(path: &Path) -> Result<File, ArchiveError> {
    File::open(path)
        .map_err(|error| ArchiveError::io(format!("open {}", quoted(path.as_os_str())), error))
}

pub(crate) fn len_of(file: &File) -> Result<u64, ArchiveError> {
    file.metadata()
        .map(|metadata| metadata.len())
        .map_err(|error| ArchiveError::io("read the file's size", error))
}

pub(crate) fn file_len(path: &Path) -> Result<u64, ArchiveError> {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| {
            ArchiveError::io(
                format!("read the size of {}", quoted(path.as_os_str())),
                error,
            )
        })
}

/// Reads at most one tar block, rewinds, and asks the bytes what they are.
const PROBE_BYTES: usize = 512;

pub(crate) fn kind_of(path: &Path, file: &mut File) -> Result<ArchiveKind, ArchiveError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| ArchiveError::io("rewind the archive", error))?;
    let mut probe = [0u8; PROBE_BYTES];
    let mut filled = 0;
    while filled < probe.len() {
        match file.read(&mut probe[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(ArchiveError::io("read the start of the archive", error));
            }
        }
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| ArchiveError::io("rewind the archive", error))?;
    ArchiveKind::detect(path, &probe[..filled]).ok_or(ArchiveError::NotAnArchive)
}

pub(crate) fn format_for(kind: ArchiveKind) -> &'static dyn Format {
    match kind {
        ArchiveKind::Zip => &super::zipfmt::FORMAT,
        ArchiveKind::Tar => &super::tarfmt::TAR,
        ArchiveKind::TarGz => &super::tarfmt::TAR_GZ,
        ArchiveKind::TarBz2 => &super::tarfmt::TAR_BZ2,
        ArchiveKind::TarXz => &super::tarfmt::TAR_XZ,
        ArchiveKind::TarZst => &super::tarfmt::TAR_ZST,
        ArchiveKind::SevenZ => &super::sevenzfmt::FORMAT,
    }
}

/// Refuses an entry whose data Gimbal will not read, or cannot read without
/// a password.
pub(crate) fn check_readable(
    entry: &Entry,
    archive: &Path,
    options: &ReadOptions<'_>,
) -> Result<(), ArchiveError> {
    if entry.unsafe_path {
        return Err(ArchiveError::UnsafeEntry {
            entry: entry.path.clone(),
        });
    }
    if entry.kind != EntryKind::File {
        return Err(ArchiveError::NotAFile {
            entry: entry.path.clone(),
        });
    }
    if entry.encrypted && !options.has_password() {
        return Err(ArchiveError::PasswordNeeded {
            archive: archive.to_path_buf(),
        });
    }
    if let Some(method) = &entry.unsupported {
        return Err(ArchiveError::UnsupportedEntry {
            entry: entry.path.clone(),
            method: method.clone(),
        });
    }
    Ok(())
}

/// Which entries a backend pass has to hand over.
#[derive(Debug, Clone, Default)]
pub(crate) struct Want {
    ordinals: Vec<u32>,
}

impl Want {
    pub(crate) fn one(ordinal: u32) -> Self {
        Want {
            ordinals: vec![ordinal],
        }
    }

    pub(crate) fn many<I: IntoIterator<Item = u32>>(ordinals: I) -> Self {
        let mut ordinals: Vec<u32> = ordinals.into_iter().collect();
        ordinals.sort_unstable();
        ordinals.dedup();
        Want { ordinals }
    }

    pub(crate) fn contains(&self, ordinal: u32) -> bool {
        self.ordinals.binary_search(&ordinal).is_ok()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ordinals.is_empty()
    }
}

/// A reader that turns a cancellation flag into an error, so a decoder stops
/// inside one large entry and not only between entries. The error is not
/// `Interrupted`: `io::copy` retries that one forever.
pub(crate) struct CancelReader<'a, R> {
    inner: R,
    cancel: &'a dyn Fn() -> bool,
}

impl<'a, R> CancelReader<'a, R> {
    pub(crate) fn new(inner: R, cancel: &'a dyn Fn() -> bool) -> Self {
        CancelReader { inner, cancel }
    }
}

fn cancelled() -> io::Error {
    io::Error::other("cancelled")
}

impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if (self.cancel)() {
            return Err(cancelled());
        }
        match self.inner.read(buffer) {
            Ok(read) => Ok(read),
            Err(_) if (self.cancel)() => Err(cancelled()),
            Err(error) => Err(error),
        }
    }
}

/// Drains an entry Gimbal does not want, checking for cancellation as it
/// goes. Bytes read only to pass over an entry are not charged to the budget.
pub(crate) fn drain(reader: &mut dyn Read, cancel: &dyn Fn() -> bool) -> Result<(), ArchiveError> {
    let mut limited = CancelReader::new(reader, cancel);
    let mut scratch = [0u8; 64 * 1024];
    loop {
        match limited.read(&mut scratch) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(_) if cancel() => return Err(ArchiveError::Cancelled),
            Err(error) => {
                return Err(ArchiveError::damaged(format!(
                    "it could not be read past ({error})"
                )));
            }
        }
    }
}

/// Copies one entry's bytes, charging the budget and reporting as it goes.
pub(crate) struct Pump<'a> {
    cancel: &'a dyn Fn() -> bool,
    budget: &'a mut Budget,
    report: Option<&'a mut dyn FnMut(u64)>,
    bytes_in_entry: u64,
    last_report: Instant,
}

impl<'a> Pump<'a> {
    pub(crate) fn new(
        cancel: &'a dyn Fn() -> bool,
        budget: &'a mut Budget,
        report: Option<&'a mut dyn FnMut(u64)>,
    ) -> Self {
        Pump {
            cancel,
            budget,
            report,
            bytes_in_entry: 0,
            last_report: Instant::now(),
        }
    }

    /// Copies `reader` to `writer` (or just counts when `writer` is `None`),
    /// and fails when the data disagrees with the entry's declared size.
    pub(crate) fn transfer(
        &mut self,
        reader: &mut dyn Read,
        mut writer: Option<&mut dyn Write>,
        entry: &Entry,
    ) -> Result<u64, ArchiveError> {
        let mut buffer = [0u8; 64 * 1024];
        loop {
            if (self.cancel)() {
                return Err(ArchiveError::Cancelled);
            }
            let read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    if (self.cancel)() {
                        return Err(ArchiveError::Cancelled);
                    }
                    continue;
                }
                Err(_) if (self.cancel)() => return Err(ArchiveError::Cancelled),
                Err(error) => {
                    return Err(ArchiveError::Damaged {
                        entry: Some(entry.path.clone()),
                        reason: error.to_string(),
                    });
                }
            };

            let now = self.bytes_in_entry.saturating_add(read as u64);
            if now > entry.size {
                return Err(ArchiveError::Damaged {
                    entry: Some(entry.path.clone()),
                    reason: "it is larger than the archive's index says".to_string(),
                });
            }
            self.budget.charge(read as u64)?;
            if let Some(writer) = writer.as_deref_mut() {
                writer.write_all(&buffer[..read]).map_err(|error| {
                    ArchiveError::io(format!("write {}", quoted(&entry.path)), error)
                })?;
            }
            self.bytes_in_entry = now;
            self.tick();
        }

        if self.bytes_in_entry != entry.size {
            return Err(ArchiveError::Damaged {
                entry: Some(entry.path.clone()),
                reason: "it is shorter than the archive's index says".to_string(),
            });
        }
        Ok(self.bytes_in_entry)
    }

    fn tick(&mut self) {
        if self.last_report.elapsed() < Duration::from_millis(PROGRESS_INTERVAL_MS) {
            return;
        }
        self.last_report = Instant::now();
        let bytes = self.bytes_in_entry;
        if let Some(report) = self.report.as_deref_mut() {
            report(bytes);
        }
    }

    pub(crate) fn finish(&mut self) {
        let bytes = self.bytes_in_entry;
        if let Some(report) = self.report.as_deref_mut() {
            report(bytes);
        }
    }
}

/// Builds [`Progress`] updates at most once per [`PROGRESS_INTERVAL_MS`].
pub(crate) struct Reporter<'a> {
    progress: Progress,
    last: Instant,
    sink: &'a mut dyn FnMut(Progress),
}

impl<'a> Reporter<'a> {
    pub(crate) fn new(
        entries_total: usize,
        bytes_total: Option<u64>,
        sink: &'a mut dyn FnMut(Progress),
    ) -> Self {
        Reporter {
            progress: Progress {
                entries_done: 0,
                entries_total,
                bytes_done: 0,
                bytes_total,
                current: OsString::new(),
            },
            last: Instant::now(),
            sink,
        }
    }

    pub(crate) fn current(&mut self, name: &OsStr) {
        self.progress.current = name.to_os_string();
    }

    pub(crate) fn bytes_done(&self) -> u64 {
        self.progress.bytes_done
    }

    pub(crate) fn add_bytes(&mut self, bytes: u64) {
        self.progress.bytes_done = self.progress.bytes_done.saturating_add(bytes);
        self.tick();
    }

    pub(crate) fn set_bytes(&mut self, bytes: u64) {
        self.progress.bytes_done = bytes;
        self.tick();
    }

    pub(crate) fn entry_done(&mut self) {
        self.progress.entries_done = self.progress.entries_done.saturating_add(1);
        self.tick();
    }

    pub(crate) fn finish(&mut self) {
        (self.sink)(self.progress.clone());
    }

    fn tick(&mut self) {
        if self.last.elapsed() < Duration::from_millis(PROGRESS_INTERVAL_MS) {
            return;
        }
        self.last = Instant::now();
        (self.sink)(self.progress.clone());
    }
}

/// Re-opens an archive for a second pass, rewound to its start.
pub(crate) fn reopen(path: &Path) -> Result<File, ArchiveError> {
    let mut file = open(path)?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| ArchiveError::io("rewind the archive", error))?;
    Ok(file)
}

/// A clone of `file`, rewound, for a backend that takes ownership.
pub(crate) fn rewind_clone(file: &File) -> Result<File, ArchiveError> {
    let mut clone = file
        .try_clone()
        .map_err(|error| ArchiveError::io("reopen the archive", error))?;
    clone
        .seek(SeekFrom::Start(0))
        .map_err(|error| ArchiveError::io("rewind the archive", error))?;
    Ok(clone)
}

/// Reads a source file while reporting the bytes it has handed over, for
/// creation. `done` is the number of bytes read from this file.
pub(crate) struct CountingReader<'r, 'a> {
    inner: File,
    cancel: &'r dyn Fn() -> bool,
    reporter: &'r mut Reporter<'a>,
    pub(crate) done: u64,
}

impl<'r, 'a> CountingReader<'r, 'a> {
    pub(crate) fn new(
        inner: File,
        cancel: &'r dyn Fn() -> bool,
        reporter: &'r mut Reporter<'a>,
    ) -> Self {
        CountingReader {
            inner,
            cancel,
            reporter,
            done: 0,
        }
    }
}

impl Read for CountingReader<'_, '_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if (self.cancel)() {
            return Err(cancelled());
        }
        let read = self.inner.read(buffer)?;
        if read > 0 {
            self.done = self.done.saturating_add(read as u64);
            self.reporter.add_bytes(read as u64);
        }
        Ok(read)
    }
}
