// SPDX-License-Identifier: GPL-3.0-or-later
//! Copies that survive the computer shutting off (P2bn; Kyle, Dec 9, 2026).
//!
//! Every regular file a job writes for the user goes to a hidden name beside
//! its final one, `.<name>.gimbal-part`, in 8 MiB chunks, gets the source's
//! metadata, and only then is linked to its final name, never over an
//! existing file. A file of 1 MiB or more is flushed (`sync_all`) before it's
//! placed. Smaller ones aren't, one by one: on btrfs a flush per file made
//! 10,000 4 KiB files take 78.7 s instead of 0.47 s (Kyle's NVMe, Dec 9).
//! Instead, each top-level item's whole filesystem is flushed once (`flush`,
//! `sync --file-system`: 0.36 s for the same files) before the job records it
//! as copied, and before any original is removed (P2bm's checked removal
//! runs after this). A resume trusts a small file under its final name only
//! once its item was recorded as copied; otherwise it copies it again.
//!
//! GIO's `g_file_copy` can't continue a file from an offset and returns once
//! the data is in the page cache, so this loop replaces it for the user's own
//! files. Administrator locations keep GIO (GVfs's admin backend).

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use gio::prelude::*;

use super::Reporter;

/// The chunk each read and write moves, and how often a cancel is noticed.
const CHUNK: usize = 8 << 20;
/// Files this size or larger are flushed one by one before they're placed.
pub const SYNC_EACH: u64 = 1 << 20;
/// How much of a partial file's end is compared with the source before a
/// resume continues it: data written just before a power cut may not have
/// reached the disk even though the length did.
const TAIL: u64 = 1 << 20;
/// The suffix of a file still being written.
pub const PART_SUFFIX: &str = ".gimbal-part";

/// The hidden name a file is written under before it's complete.
pub fn part_path(final_path: &Path) -> PathBuf {
    let name = final_path.file_name().unwrap_or_default();
    let mut part = OsString::from(".");
    part.push(name);
    part.push(PART_SUFFIX);
    final_path.with_file_name(part)
}

/// Whether a file name is one of Gimbal's partial files.
pub fn is_part_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_bytes();
    bytes.starts_with(b".") && bytes.ends_with(PART_SUFFIX.as_bytes())
}

/// Copy one regular file to `dst` durably. With `resume`, a partial file
/// left by an interrupted job is continued when its end matches the source;
/// otherwise it starts over. A cancel or failure removes the partial file
/// (the job is over, so nothing would resume it); only a killed process
/// leaves one. `reporter.no_space` is set when the target filesystem is full.
pub(super) fn copy_file(
    src: &Path,
    dst: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
    resume: bool,
) -> Result<(), String> {
    let part = part_path(dst);
    let result = copy_into_part(src, &part, reporter, cancellable, resume)
        .and_then(|()| finish_part(src, &part, dst));
    if let Err(error) = &result {
        if error.kind() == ErrorKind::StorageFull {
            reporter.no_space = true;
        }
        let _ = fs::remove_file(&part);
        if is_cancelled(cancellable) {
            return Err("cancelled".to_string());
        }
    }
    result.map_err(|error| error.to_string())
}

fn is_cancelled(cancellable: Option<&gio::Cancellable>) -> bool {
    cancellable.is_some_and(|cancellable| cancellable.is_cancelled())
}

fn copy_into_part(
    src: &Path,
    part: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
    resume: bool,
) -> io::Result<()> {
    let mut input = File::open(src)?;
    let length = input.metadata()?.len();
    let start = match resume {
        true => resumable_length(&mut input, part, length).unwrap_or(0),
        false => 0,
    };
    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(start == 0)
        .open(part)?;
    if start > 0 {
        output.set_len(start)?;
        output.seek(SeekFrom::Start(start))?;
        input.seek(SeekFrom::Start(start))?;
        reporter.bytes_done += start;
        reporter.report();
    }
    let mut buffer = vec![0u8; CHUNK];
    loop {
        if is_cancelled(cancellable) {
            return Err(io::Error::new(ErrorKind::Interrupted, "cancelled"));
        }
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
        reporter.bytes_done += read as u64;
        reporter.report();
    }
    if length >= SYNC_EACH {
        output.sync_all()?;
    }
    Ok(())
}

/// How much of an existing partial file can be kept: its length, when that
/// isn't past the source's end and its last `TAIL` bytes match the source.
fn resumable_length(input: &mut File, part: &Path, length: u64) -> Option<u64> {
    let have = fs::metadata(part).ok()?.len();
    if have == 0 || have > length {
        return None;
    }
    let from = have.saturating_sub(TAIL);
    let size = usize::try_from(have - from).ok()?;
    let mut ours = vec![0u8; size];
    let mut theirs = vec![0u8; size];
    let mut partial = File::open(part).ok()?;
    partial.seek(SeekFrom::Start(from)).ok()?;
    partial.read_exact(&mut ours).ok()?;
    input.seek(SeekFrom::Start(from)).ok()?;
    input.read_exact(&mut theirs).ok()?;
    input.seek(SeekFrom::Start(0)).ok()?;
    (ours == theirs).then_some(have)
}

/// Give the finished partial file the source's metadata, put it under its
/// final name without replacing anything, and flush the folder.
fn finish_part(src: &Path, part: &Path, dst: &Path) -> io::Result<()> {
    // Permissions, times and the rest, as G_FILE_COPY_ALL_METADATA gave
    // before. A failure here (an owner the user can't set) isn't the data's.
    if let Err(error) = gio::File::for_path(src).copy_attributes(
        &gio::File::for_path(part),
        gio::FileCopyFlags::NOFOLLOW_SYMLINKS | gio::FileCopyFlags::ALL_METADATA,
        gio::Cancellable::NONE,
    ) {
        super::log_event(&format!(
            "copy: some metadata of {} wasn't kept: {error}",
            src.display()
        ));
    }
    place(part, dst)
}

/// Flush the filesystem holding `path` to disk: `sync --file-system`
/// (syncfs). Called once per top-level item, before the job records it as
/// copied and before any original is removed. If `sync` can't be run, every
/// file under `path` is flushed one by one instead (slow, but safe).
pub(super) fn flush(path: &Path) {
    let existing = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .unwrap_or(path);
    let synced = std::process::Command::new("sync")
        .arg("--file-system")
        .arg(existing)
        .status()
        .is_ok_and(|status| status.success());
    if !synced {
        super::log_event(&format!(
            "copy: `sync --file-system` failed for {}; flushing each file",
            existing.display()
        ));
        flush_each(path);
    }
}

fn flush_each(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                flush_each(&entry.path());
            }
        }
        sync_folder(path);
    } else if metadata.is_file()
        && let Ok(file) = File::open(path)
    {
        let _ = file.sync_all();
    }
}

/// Move `part` to `dst` without replacing an existing `dst`: a hard link
/// (which fails when `dst` exists) and an unlink, or a checked rename on a
/// filesystem without hard links.
pub(super) fn place(part: &Path, dst: &Path) -> io::Result<()> {
    match fs::hard_link(part, dst) {
        Ok(()) => fs::remove_file(part),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(io::Error::new(
            ErrorKind::AlreadyExists,
            format!("{} appeared meanwhile; nothing was replaced", dst.display()),
        )),
        Err(_) if fs::symlink_metadata(dst).is_err() => fs::rename(part, dst),
        Err(error) => Err(error),
    }
}

/// Flush a folder's entries (a rename or a new name) to disk.
pub(super) fn sync_folder(folder: &Path) {
    if let Ok(handle) = File::open(folder) {
        let _ = handle.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_names_are_hidden_and_recognised() {
        let part = part_path(Path::new("/x/Report 2026.pdf"));
        assert_eq!(part, Path::new("/x/.Report 2026.pdf.gimbal-part"));
        assert!(is_part_name(part.file_name().unwrap()));
        assert!(!is_part_name(std::ffi::OsStr::new("Report.pdf")));
        assert!(!is_part_name(std::ffi::OsStr::new(".hidden")));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gimbal-p2bn-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_partial_file_is_resumed_only_when_its_end_matches() {
        let dir = scratch("tail");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let src = dir.join("src.bin");
        fs::write(&src, &data).unwrap();
        let part = dir.join(".dst.bin.gimbal-part");
        fs::write(&part, &data[..2_500_000]).unwrap();
        let mut input = File::open(&src).unwrap();
        assert_eq!(
            resumable_length(&mut input, &part, data.len() as u64),
            Some(2_500_000)
        );
        // A partial whose end was never written (zeros after a power cut).
        let mut spoiled = data[..2_500_000].to_vec();
        spoiled[2_499_000..].fill(0);
        fs::write(&part, &spoiled).unwrap();
        assert_eq!(resumable_length(&mut input, &part, data.len() as u64), None);
        // Longer than the source: not ours to continue.
        fs::write(&part, [&data[..], b"extra"].concat()).unwrap();
        assert_eq!(resumable_length(&mut input, &part, data.len() as u64), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn placing_never_replaces_a_file() {
        let dir = scratch("place");
        fs::write(dir.join("part"), b"new").unwrap();
        fs::write(dir.join("dst"), b"old").unwrap();
        let error = place(&dir.join("part"), &dir.join("dst")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(dir.join("dst")).unwrap(), b"old");
        fs::remove_file(dir.join("dst")).unwrap();
        place(&dir.join("part"), &dir.join("dst")).unwrap();
        assert_eq!(fs::read(dir.join("dst")).unwrap(), b"new");
        assert!(!dir.join("part").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
