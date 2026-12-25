// SPDX-License-Identifier: GPL-3.0-or-later
//! Copies that survive the computer shutting off (P2bn; Kyle, Dec 9, 2026).
//!
//! Every regular file a job writes for the user goes to a hidden name beside
//! its final one, `.<name>.gimbal-part`, in 8 MiB pieces the kernel copies
//! (btrfs shares them on one drive, and holes stay holes), gets the source's
//! metadata, and only then is linked to its final name, never over an
//! existing file. A file of 1 MiB or more is flushed (`sync_all`) before it's
//! placed. Smaller ones aren't, one by one: on btrfs a flush per file made
//! 10,000 4 KiB files take 78.7 s instead of 0.47 s (Kyle's NVMe, Dec 9).
//! Instead, the whole filesystem is flushed once for a group of top-level items
//! (`flush_all`, `sync --file-system`: 0.36 s for the same files) before the
//! job records them as copied, and before any original is removed (P2bm's
//! checked removal runs after this). A resume trusts a file under its final name only when it
//! still matches the original (`finished_copy`), and continues a partial file
//! only when the note beside the journal says the original hasn't changed
//! since the partial was begun (`journal::PartialNote`).
//!
//! GIO's `g_file_copy` can't continue a file from an offset and returns once
//! the data is in the page cache, so this loop replaces it for the user's own
//! files. Administrator locations keep GIO (GVfs's admin backend).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use gio::prelude::*;

use super::Reporter;
use super::journal::{PartialNote, SourceStamp};

/// The piece the kernel copies at a time, and how often a cancel is noticed.
const CHUNK: usize = 8 << 20;
/// Files this size or larger are flushed one by one before they're placed.
pub const SYNC_EACH: u64 = 1 << 20;
/// How much of a partial file's end is compared with the source before a
/// resume continues it: data written just before a power cut may not have
/// reached the disk even though the length did.
const TAIL: u64 = 1 << 20;
/// Files smaller than this get no note of which version is being copied, so a
/// resume starts them over: copying one again costs less than a note each.
const NOTE_EACH: u64 = CHUNK as u64;
/// The longest file name Linux filesystems take, in bytes.
const MAX_NAME_BYTES: usize = 255;
/// The suffix of a file still being written.
pub const PART_SUFFIX: &str = ".gimbal-part";

/// The hidden name a file is written under before it's complete. A name too
/// long to take the extra bytes is shortened, with a number made from the
/// whole name so a resume finds it again and no neighbour shares it.
pub fn part_path(final_path: &Path) -> PathBuf {
    let name = final_path.file_name().unwrap_or_default();
    let mut part = OsString::from(".");
    if 1 + name.len() + PART_SUFFIX.len() <= MAX_NAME_BYTES {
        part.push(name);
    } else {
        let mark = format!("~{:016x}", fnv1a(name.as_bytes()));
        let room = MAX_NAME_BYTES - 1 - mark.len() - PART_SUFFIX.len();
        part.push(shortened(name, room));
        part.push(mark);
    }
    part.push(PART_SUFFIX);
    final_path.with_file_name(part)
}

/// The start of `name`, at most `room` bytes, never cutting a UTF-8 letter in
/// half (some filesystems refuse such a name).
pub(super) fn shortened(name: &OsStr, room: usize) -> &OsStr {
    let bytes = name.as_bytes();
    let mut end = room.min(bytes.len());
    while end > 0 && end < bytes.len() && bytes[end] & 0b1100_0000 == 0b1000_0000 {
        end -= 1;
    }
    OsStr::from_bytes(&bytes[..end])
}

/// FNV-1a, 64 bits: the same number for the same name in every version of
/// Gimbal Files, which the standard library's hasher doesn't promise.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Whether a file name is one of Gimbal's partial files.
pub fn is_part_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_bytes();
    bytes.starts_with(b".") && bytes.ends_with(PART_SUFFIX.as_bytes())
}

/// Copy one regular file to `dst` durably. With `resume`, a partial file
/// left by an interrupted job is continued when the original is the one it
/// was begun from and its end matches; otherwise it starts over. A cancel or
/// failure removes the partial file (the job is over, so nothing would resume
/// it); a killed process leaves one, and so does a job that is stopped because
/// the app is closing. `reporter.no_space` is set when the target filesystem
/// is full.
pub(super) fn copy_file(
    src: &Path,
    dst: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
    resume: bool,
) -> Result<(), String> {
    let part = part_path(dst);
    let result = copy_into_part(src, &part, reporter, cancellable, resume)
        .and_then(|(output, stamp)| finish_part(src, output, stamp, &part, dst));
    if let Err(error) = &result {
        if error.kind() == ErrorKind::StorageFull {
            reporter.no_space = true;
        }
        let cancelled = is_cancelled(cancellable);
        // Without a note of the original, a resume starts the file over.
        let noted = fs::metadata(&part).is_ok_and(|written| written.len() >= NOTE_EACH);
        if !(cancelled && noted && reporter.kept_for_next_time()) {
            let _ = fs::remove_file(&part);
        }
        if cancelled {
            return Err("cancelled".to_string());
        }
    }
    result.map_err(|error| error.to_string())
}

fn is_cancelled(cancellable: Option<&gio::Cancellable>) -> bool {
    cancellable.is_some_and(|cancellable| cancellable.is_cancelled())
}

/// Write `src` to `part`. Returns the open partial file, and which version of
/// the original it holds.
fn copy_into_part(
    src: &Path,
    part: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
    resume: bool,
) -> io::Result<(File, SourceStamp)> {
    let mut input = File::open(src)?;
    let stamp = SourceStamp::of(&input.metadata()?);
    let length = stamp.size;
    let note = PartialNote {
        source: src.to_path_buf(),
        stamp,
    };
    let same_original = resume
        && reporter
            .partial_note
            .as_deref()
            .and_then(PartialNote::load)
            .is_some_and(|noted| noted == note);
    let start = match same_original {
        true => resumable_length(&mut input, part, length).unwrap_or(0),
        false => 0,
    };
    let mut output = if start > 0 {
        let mut output = OpenOptions::new().write(true).open(part)?;
        output.set_len(start)?;
        output.seek(SeekFrom::Start(start))?;
        input.seek(SeekFrom::Start(start))?;
        reporter.bytes_done += start;
        reporter.report();
        super::log_event(&format!(
            "copy: continuing {} from {start} bytes",
            part.display()
        ));
        output
    } else {
        // An older partial goes before the note names this version: the note
        // must never vouch for bytes written from another one.
        match fs::remove_file(part) {
            Ok(()) => sync_folder(part.parent().unwrap_or(part)),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if length >= NOTE_EACH
            && let Some(path) = &reporter.partial_note
            && let Err(error) = note.save(path)
        {
            super::log_event(&format!(
                "journal: {} couldn't be written, so a resume starts this file over: {error}",
                path.display()
            ));
        }
        OpenOptions::new().write(true).create_new(true).open(part)?
    };
    copy_pieces(&mut input, &mut output, start, reporter, cancellable)?;
    if length >= SYNC_EACH {
        output.sync_all()?;
    }
    Ok((output, stamp))
}

/// Copy everything from `position` on, with both files there. The kernel moves
/// each piece itself (`io::copy` between files is `copy_file_range`), so on
/// btrfs and XFS a copy on one drive shares the original's data: no time and
/// no space, whatever its size. In pieces, so the bar moves and a cancel is
/// noticed. The holes of a sparse file, such as a virtual machine's disk, stay
/// holes.
fn copy_pieces(
    input: &mut File,
    output: &mut File,
    mut position: u64,
    reporter: &mut Reporter<'_>,
    cancellable: Option<&gio::Cancellable>,
) -> io::Result<()> {
    let metadata = input.metadata()?;
    // `blocks` counts 512 bytes each. A compressed file has few of them too,
    // and no holes: asking costs it nothing.
    let sparse = metadata.blocks().saturating_mul(512) < metadata.len();
    loop {
        if is_cancelled(cancellable) {
            return Err(io::Error::new(ErrorKind::Interrupted, "cancelled"));
        }
        let mut piece = CHUNK as u64;
        let mut from = position;
        if sparse {
            match next_data(input, position)? {
                Some((data, end)) => {
                    from = data;
                    piece = piece.min(end - data);
                }
                // Only a hole is left, up to the end of the file.
                None => {
                    let end = input.metadata()?.len().max(position);
                    output.set_len(end)?;
                    reporter.bytes_done += end - position;
                    reporter.report();
                    return Ok(());
                }
            }
            input.seek(SeekFrom::Start(from))?;
            output.seek(SeekFrom::Start(from))?;
        }
        let copied = io::copy(&mut (&*input).take(piece), output)?;
        if copied == 0 {
            return Ok(());
        }
        reporter.bytes_done += from - position + copied;
        reporter.report();
        position = from + copied;
    }
}

/// Where the next data at or after `position` begins, and where it ends; `None`
/// when there is only a hole left, or nothing. A filesystem that can't tell
/// calls all of it data.
fn next_data(file: &File, position: u64) -> io::Result<Option<(u64, u64)>> {
    use rustix::fs::{SeekFrom, seek};
    use rustix::io::Errno;
    let data = match seek(file, SeekFrom::Data(position)) {
        Ok(data) => data,
        Err(Errno::NXIO) => return Ok(None),
        Err(Errno::INVAL) => return Ok(Some((position, u64::MAX))),
        Err(error) => return Err(error.into()),
    };
    let end = seek(file, SeekFrom::Hole(data))?;
    Ok(Some((data, end)))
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
fn finish_part(
    src: &Path,
    output: File,
    stamp: SourceStamp,
    part: &Path,
    dst: &Path,
) -> io::Result<()> {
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
    // The original was written to while it was being read, so the copy may mix
    // two versions. It keeps the time of the version it was begun from: a
    // move then compares the contents before it removes anything
    // (`home_trash::compare`).
    let now = fs::metadata(src).map(|metadata| SourceStamp::of(&metadata));
    if !now.is_ok_and(|now| (now.size, now.mtime) == (stamp.size, stamp.mtime)) {
        super::log_event(&format!("copy: {} changed meanwhile", src.display()));
        if let Ok(nanos) = u64::try_from(stamp.mtime) {
            let _ = output.set_modified(UNIX_EPOCH + Duration::from_nanos(nanos));
        }
    }
    drop(output);
    place(part, dst)
}

/// What a resume finds under a file's final name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Finished {
    /// The whole file, still the same as the original.
    Whole,
    /// This job's own copy, whose contents never reached the disk before the
    /// computer shut off: safe to remove and copy again.
    Spoiled,
    /// It differs from the original, and either of the two may have been
    /// edited since: neither may be removed.
    Changed,
}

/// Judge the file at `dst` that a stopped job had (or seems to have) finished.
pub(super) fn finished_copy(src: &Path, dst: &Path) -> io::Result<Finished> {
    let (source, copy) = (fs::metadata(src)?, fs::symlink_metadata(dst)?);
    if !source.is_file() || !copy.is_file() {
        return Ok(Finished::Changed);
    }
    let same_time = same_time(&source, &copy);
    // A big file was flushed before it got its final name.
    if source.len() >= SYNC_EACH && source.len() == copy.len() && same_time {
        return Ok(Finished::Whole);
    }
    if source.len() == copy.len() && same_content(src, dst)? {
        return Ok(Finished::Whole);
    }
    // A small one wasn't flushed: its name and times can be there without its
    // contents. An edit would have given it a time of its own.
    if source.len() < SYNC_EACH && (same_time || only_zeros(dst)?) {
        return Ok(Finished::Spoiled);
    }
    Ok(Finished::Changed)
}

/// Whether `copy` carries `source`'s modification time, as every finished
/// copy does. Filesystems keep times to different steps (FAT to 2 seconds,
/// exFAT to 10 ms, NTFS to 100 ns) and round down to them.
pub(super) fn same_time(source: &fs::Metadata, copy: &fs::Metadata) -> bool {
    let nanos =
        |m: &fs::Metadata| i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    same_step(nanos(source), nanos(copy))
}

fn same_step(source: i128, copy: i128) -> bool {
    [
        1,
        100,
        1_000,
        1_000_000,
        10_000_000,
        1_000_000_000,
        2_000_000_000,
    ]
    .iter()
    .any(|step| source - source.rem_euclid(*step) == copy)
}

/// Whether two files hold the same bytes.
pub(super) fn same_content(one: &Path, other: &Path) -> io::Result<bool> {
    let (mut one, mut other) = (File::open(one)?, File::open(other)?);
    let (mut ours, mut theirs) = (vec![0u8; SYNC_EACH as usize], vec![0u8; SYNC_EACH as usize]);
    loop {
        let read = read_full(&mut one, &mut ours)?;
        if read != read_full(&mut other, &mut theirs)? || ours[..read] != theirs[..read] {
            return Ok(false);
        }
        if read == 0 {
            return Ok(true);
        }
    }
}

/// Fill `buffer`, or as much of it as the file still has.
fn read_full(file: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Whether a small file is empty or holds only zero bytes, as one whose
/// contents never reached the disk does.
fn only_zeros(path: &Path) -> io::Result<bool> {
    if fs::metadata(path)?.len() >= SYNC_EACH {
        return Ok(false);
    }
    Ok(fs::read(path)?.iter().all(|byte| *byte == 0))
}

/// [`flush_all`] for one item.
pub(super) fn flush(path: &Path) {
    flush_all(&[path.to_path_buf()]);
}

/// Flush the filesystems holding `paths` to disk, each once: `sync
/// --file-system` (syncfs). Called before the job records the items there as
/// copied and before any original is removed. If `sync` can't be run, every
/// file under each of the paths is flushed one by one instead (slow, but
/// safe).
pub(super) fn flush_all(paths: &[PathBuf]) {
    let mut drives: BTreeMap<Option<u64>, Vec<&Path>> = BTreeMap::new();
    for path in paths {
        let drive = super::home_trash::device_near(path);
        drives.entry(drive).or_default().push(path);
    }
    for paths in drives.values() {
        let existing = paths[0]
            .ancestors()
            .find(|ancestor| ancestor.exists())
            .unwrap_or(paths[0]);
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
            for path in paths {
                flush_each(path);
            }
        }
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

/// Put a finished partial file under its final name, never over another file.
fn place(part: &Path, dst: &Path) -> io::Result<()> {
    crate::fsutil::place(part, dst).map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => io::Error::new(
            ErrorKind::AlreadyExists,
            format!("{} appeared meanwhile; nothing was replaced", dst.display()),
        ),
        _ => error,
    })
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
    use std::io::Write;

    #[test]
    fn partial_names_are_hidden_and_recognised() {
        let part = part_path(Path::new("/x/Report 2026.pdf"));
        assert_eq!(part, Path::new("/x/.Report 2026.pdf.gimbal-part"));
        assert!(is_part_name(part.file_name().unwrap()));
        assert!(!is_part_name(std::ffi::OsStr::new("Report.pdf")));
        assert!(!is_part_name(std::ffi::OsStr::new(".hidden")));
    }

    #[test]
    fn a_long_name_gets_a_shorter_partial_name_of_its_own() {
        // The longest name that still fits as it is.
        let fits = "a".repeat(242);
        assert_eq!(
            part_path(Path::new(&fits)).as_os_str().len(),
            MAX_NAME_BYTES
        );
        // Accented letters are two bytes each: the cut never splits one.
        let one = format!("{}1", "é".repeat(127));
        let other = format!("{}2", "é".repeat(127));
        assert_eq!(one.len(), MAX_NAME_BYTES);
        let (a, b) = (part_path(Path::new(&one)), part_path(Path::new(&other)));
        for part in [&a, &b] {
            assert!(part.as_os_str().len() <= MAX_NAME_BYTES);
            assert!(part.to_str().is_some(), "still UTF-8");
            assert!(is_part_name(part.file_name().unwrap()));
        }
        assert_ne!(a, b);
        assert_eq!(a, part_path(Path::new(&one)), "a resume finds it again");
    }

    #[test]
    fn times_match_across_the_steps_filesystems_keep() {
        let source = 1_700_000_001_234_567_891;
        for copy in [
            source,
            1_700_000_001_234_567_800, // NTFS
            1_700_000_001_234_567_000,
            1_700_000_001_230_000_000, // exFAT
            1_700_000_001_000_000_000, // HFS+
            1_700_000_000_000_000_000, // FAT
        ] {
            assert!(same_step(source, copy), "{copy}");
        }
        assert!(!same_step(source, source + 1), "newer");
        assert!(!same_step(source, source - 500), "an older version's");
    }

    #[test]
    fn a_finished_copy_is_judged_by_its_contents() {
        let dir = scratch("finished");
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        let stamp = |path: &Path, seconds: u64| {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap()
        };
        let judge = |source: &[u8], copy: &[u8], copy_time: u64| {
            fs::write(&src, source).unwrap();
            fs::write(&dst, copy).unwrap();
            stamp(&src, 1_700_000_000);
            stamp(&dst, copy_time);
            finished_copy(&src, &dst).unwrap()
        };
        let (same, later) = (1_700_000_000, 1_700_000_100);
        assert_eq!(judge(b"text", b"text", same), Finished::Whole);
        assert_eq!(judge(b"text", b"text", later), Finished::Whole);
        // Never flushed: the times are there, the contents aren't.
        assert_eq!(judge(b"text", b"", same), Finished::Spoiled);
        assert_eq!(judge(b"text", b"\0\0\0\0", later), Finished::Spoiled);
        assert_eq!(judge(b"text", b"te\0\0", same), Finished::Spoiled);
        // Edited, on either side.
        assert_eq!(judge(b"text", b"mine", later), Finished::Changed);
        assert_eq!(judge(b"text", b"text and more", later), Finished::Changed);
        // A big one is whole once it has its name, so a difference is an edit.
        let big = vec![7u8; SYNC_EACH as usize];
        let mut edited = big.clone();
        edited[3] = 8;
        assert_eq!(judge(&big, &big, same), Finished::Whole);
        assert_eq!(judge(&big, &edited, later), Finished::Changed);
        assert_eq!(judge(&big, &big[1..], same), Finished::Changed);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_written_to_while_its_copied_keeps_the_older_time() {
        let dir = scratch("meanwhile");
        let (src, dst) = (dir.join("src.bin"), dir.join("dst.bin"));
        fs::write(&src, vec![1u8; 3 * CHUNK]).unwrap();
        let mut progress = |progress: super::super::Progress| {
            if progress.bytes_done == CHUNK as u64 {
                // Another program changes a part that was already read.
                let mut file = File::options().write(true).open(&src).unwrap();
                file.write_all(b"edited").unwrap();
            }
        };
        let mut reporter = super::super::Reporter {
            progress: &mut progress,
            items_total: 1,
            items_done: 0,
            bytes_done: 0,
            bytes_total: None,
            no_space: false,
            counted: None,
            partial_note: None,
        };
        copy_file(&src, &dst, &mut reporter, None, false).unwrap();
        let facts = |path: &Path| fs::metadata(path).unwrap();
        assert!(!same_time(&facts(&src), &facts(&dst)));
        assert!(super::super::home_trash::compare(&src, &dst).is_err());
        fs::remove_dir_all(&dir).unwrap();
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

    /// Holes at the start, between data and at the end, from any position.
    #[test]
    fn a_sparse_file_keeps_its_holes() {
        let dir = scratch("sparse");
        let source = dir.join("vm.img");
        let mut file = File::create(&source).unwrap();
        for (at, text) in [(40u64 << 20, "one"), (70 << 20, "two")] {
            file.seek(SeekFrom::Start(at)).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }
        file.set_len(200 << 20).unwrap();
        drop(file);
        let blocks = fs::metadata(&source).unwrap().blocks();
        assert!(blocks < 1000, "/tmp keeps holes");

        // To another filesystem, where nothing can be shared.
        let far = PathBuf::from("/dev/shm").join(dir.file_name().unwrap());
        fs::create_dir(&far).unwrap();
        for start in [0u64, 50 << 20, 70 << 20, 90 << 20] {
            for folder in [&dir, &far] {
                let target = folder.join(format!("copy-{start}"));
                let mut done = 0;
                let mut progress = |progress: super::super::Progress| done = progress.bytes_done;
                let mut reporter = super::super::Reporter {
                    progress: &mut progress,
                    items_total: 1,
                    items_done: 0,
                    bytes_done: start,
                    bytes_total: None,
                    no_space: false,
                    counted: None,
                    partial_note: None,
                };
                let mut input = File::open(&source).unwrap();
                let mut output = File::create(&target).unwrap();
                io::copy(&mut (&input).take(start), &mut output).unwrap();
                let before = output.metadata().unwrap().blocks();
                input.seek(SeekFrom::Start(start)).unwrap();
                copy_pieces(&mut input, &mut output, start, &mut reporter, None).unwrap();
                assert_eq!(done, 200 << 20, "the bar reaches the end");
                assert!(same_content(&source, &target).unwrap());
                let after = output.metadata().unwrap().blocks();
                assert!(after - before < 1000, "{} filled up", target.display());
            }
        }
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&far).unwrap();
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

        // The same without hard links.
        crate::fsutil::NO_HARD_LINKS.set(true);
        fs::write(dir.join("part"), b"newer").unwrap();
        let error = place(&dir.join("part"), &dir.join("dst")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(dir.join("dst")).unwrap(), b"new");
        fs::remove_file(dir.join("dst")).unwrap();
        place(&dir.join("part"), &dir.join("dst")).unwrap();
        assert_eq!(fs::read(dir.join("dst")).unwrap(), b"newer");
        crate::fsutil::NO_HARD_LINKS.set(false);
        fs::remove_dir_all(&dir).unwrap();
    }
}
