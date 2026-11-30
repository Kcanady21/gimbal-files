// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests for the archive module, on scratch archives under
//! `/tmp/gimbal-p2ay-*` that each test creates and removes.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use tar::{Builder, EntryType, Header};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::*;

/// A tar.bz2 of `hello.txt`, made once with `bzip2`.
const TAR_BZ2: &[u8] = include_bytes!("fixtures/tar_bz2.bin");
/// A tar.zst of `hello.txt`, made once with `zstd`.
const TAR_ZST: &[u8] = include_bytes!("fixtures/tar_zst.bin");
/// A zip with one ZipCrypto-encrypted entry, made once with `zip -P secret`.
const ENCRYPTED_ZIP: &[u8] = include_bytes!("fixtures/enc.zip");

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "gimbal-p2ay-{label}-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("scratch folder");
        Scratch { path }
    }

    fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent folder");
    }
    fs::write(path, contents).expect("write a test file");
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).expect("read a test file")
}

fn names(index: &ArchiveIndex, folder: &str) -> Vec<String> {
    index
        .children(folder)
        .iter()
        .map(|entry| entry.name().to_string_lossy().into_owned())
        .collect()
}

fn index_of(path: &Path) -> ArchiveIndex {
    let cancel = || false;
    list(path, &ArchiveLimits::default(), &cancel).expect("list the archive")
}

fn extract_all(path: &Path, target: &Path) -> ExtractReport {
    let cancel = || false;
    let mut progress = |_progress: Progress| {};
    extract(
        path,
        &[],
        target,
        ConflictPolicy::Skip,
        &ArchiveLimits::default(),
        &cancel,
        &mut progress,
    )
    .expect("extract the archive")
}

fn archive(kind: ArchiveKind, sources: &[PathBuf], base: &Path, dest: &Path) -> CreateReport {
    let cancel = || false;
    let mut progress = |_progress: Progress| {};
    create(
        kind,
        sources,
        base,
        dest,
        CreateOptions::default(),
        &cancel,
        &mut progress,
    )
    .expect("create the archive")
}

#[test]
fn zip_round_trip() {
    let scratch = Scratch::new("zip-round");
    let base = scratch.join("src");
    write(&base.join("a.txt"), b"hello");
    write(&base.join("sub/b.bin"), &[0, 1, 2, 255]);
    fs::create_dir_all(base.join("empty")).unwrap();

    let dest = scratch.join("out.zip");
    let report = archive(
        ArchiveKind::Zip,
        &[base.join("a.txt"), base.join("sub"), base.join("empty")],
        &base,
        &dest,
    );
    assert_eq!(report.entries, 4);

    let index = index_of(&dest);
    assert_eq!(names(&index, ""), ["a.txt", "empty", "sub"]);
    assert_eq!(names(&index, "sub"), ["b.bin"]);
    assert_eq!(index.entry(Path::new("a.txt")).unwrap().size, 5);
    assert_eq!(index.entry(Path::new("sub/b.bin")).unwrap().size, 4);

    let out = scratch.join("out");
    let report = extract_all(&dest, &out);
    assert_eq!(report.extracted(), 4);
    assert_eq!(read(&out.join("a.txt")), b"hello");
    assert_eq!(read(&out.join("sub/b.bin")), [0, 1, 2, 255]);
    assert!(out.join("empty").is_dir());

    let mut bytes = Vec::new();
    let cancel = || false;
    let written = read_entry(
        &dest,
        "sub/b.bin",
        &mut bytes,
        &ArchiveLimits::default(),
        &cancel,
    )
    .unwrap();
    assert_eq!(written, 4);
    assert_eq!(bytes, [0, 1, 2, 255]);
}

#[test]
fn sevenz_round_trip() {
    let scratch = Scratch::new("7z-round");
    let base = scratch.join("src");
    write(&base.join("a.txt"), b"hello 7z");
    write(&base.join("sub/b.txt"), b"second");

    let dest = scratch.join("out.7z");
    let report = archive(
        ArchiveKind::SevenZ,
        &[base.join("a.txt"), base.join("sub")],
        &base,
        &dest,
    );
    assert_eq!(report.entries, 3);

    let index = index_of(&dest);
    assert_eq!(names(&index, ""), ["a.txt", "sub"]);
    assert_eq!(names(&index, "sub"), ["b.txt"]);

    let out = scratch.join("out");
    extract_all(&dest, &out);
    assert_eq!(read(&out.join("a.txt")), b"hello 7z");
    assert_eq!(read(&out.join("sub/b.txt")), b"second");
}

#[test]
fn tar_gz_and_xz_round_trip() {
    for kind in [ArchiveKind::TarGz, ArchiveKind::TarXz] {
        let scratch = Scratch::new(kind.label());
        let base = scratch.join("src");
        write(&base.join("a.txt"), b"hello tar");
        write(&base.join("sub/b.txt"), b"deeper");

        let dest = scratch.join(format!("out.{}", kind.extension()));
        archive(kind, &[base.join("a.txt"), base.join("sub")], &base, &dest);

        let index = index_of(&dest);
        assert_eq!(names(&index, ""), ["a.txt", "sub"]);
        assert_eq!(names(&index, "sub"), ["b.txt"]);

        let out = scratch.join("out");
        extract_all(&dest, &out);
        assert_eq!(read(&out.join("a.txt")), b"hello tar");
        assert_eq!(read(&out.join("sub/b.txt")), b"deeper");
    }
}

#[test]
fn reads_every_tar_wrapper() {
    let scratch = Scratch::new("tar-wrappers");

    let plain = scratch.join("plain.tar");
    {
        let file = File::create(&plain).unwrap();
        let mut builder = Builder::new(file);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(5);
        header.set_mode(0o644);
        header.set_mtime(0);
        builder
            .append_data(&mut header, "plain.txt", &b"plain"[..])
            .unwrap();
        builder.finish().unwrap();
    }
    fs::write(scratch.join("bz2.tar.bz2"), TAR_BZ2).unwrap();
    fs::write(scratch.join("zst.tar.zst"), TAR_ZST).unwrap();

    let base = scratch.join("src");
    write(&base.join("gz.txt"), b"gzip");
    let gz = scratch.join("gz.tar.gz");
    archive(ArchiveKind::TarGz, &[base.join("gz.txt")], &base, &gz);
    let xz = scratch.join("xz.tar.xz");
    archive(ArchiveKind::TarXz, &[base.join("gz.txt")], &base, &xz);

    for (path, folder, file, contents) in [
        (plain, "", "plain.txt", &b"plain"[..]),
        (
            scratch.join("bz2.tar.bz2"),
            "",
            "hello.txt",
            b"hello from the fixture\n",
        ),
        (
            scratch.join("zst.tar.zst"),
            "",
            "hello.txt",
            b"hello from the fixture\n",
        ),
        (gz, "", "gz.txt", b"gzip"),
        (xz, "", "gz.txt", b"gzip"),
    ] {
        let index = index_of(&path);
        assert_eq!(names(&index, folder), [file], "{}", path.display());
        let out = scratch.join(format!("out-{}", file));
        extract_all(&path, &out);
        assert_eq!(read(&out.join(file)), contents, "{}", path.display());
    }
}

#[test]
fn awkward_names_survive_a_tar_round_trip() {
    let scratch = Scratch::new("names");
    let base = scratch.join("src");
    write(&base.join("with space.txt"), b"space");
    write(&base.join("unicod\u{e9}.txt"), b"unicode");
    write(&base.join("line\nbreak.txt"), b"newline");
    let raw = OsString::from_vec(b"bad\xff.txt".to_vec());
    write(&base.join(&raw), b"raw");

    let dest = scratch.join("names.tar.gz");
    archive(
        ArchiveKind::TarGz,
        std::slice::from_ref(&base),
        &base,
        &dest,
    );

    let index = index_of(&dest);
    assert_eq!(index.children("").len(), 4);
    assert!(index.entry(Path::new(&raw)).is_some());

    let out = scratch.join("out");
    extract_all(&dest, &out);
    assert_eq!(read(&out.join("with space.txt")), b"space");
    assert_eq!(read(&out.join("unicod\u{e9}.txt")), b"unicode");
    assert_eq!(read(&out.join("line\nbreak.txt")), b"newline");
    assert_eq!(read(&out.join(&raw)), b"raw");
}

#[test]
fn zip_slip_entries_are_listed_and_refused() {
    let scratch = Scratch::new("zip-slip");
    let dest = scratch.join("hostile.zip");
    {
        let file = File::create(&dest).unwrap();
        let mut zip = ZipWriter::new(file);
        for (name, body) in [
            (&b"../evil"[..], &b"evil"[..]),
            (b"/abs", b"abs"),
            (b"good.txt", b"good"),
        ] {
            zip.start_file_with_options(SimpleFileOptions::default().name(name))
                .unwrap();
            zip.write_all(body).unwrap();
        }
        zip.add_symlink("link", "/etc", SimpleFileOptions::default())
            .unwrap();
        zip.add_symlink(
            "chain",
            "../../../../etc/passwd",
            SimpleFileOptions::default(),
        )
        .unwrap();
        zip.finish().unwrap();
    }

    let index = index_of(&dest);
    assert_eq!(
        names(&index, ""),
        ["../evil", "/abs", "chain", "good.txt", "link"]
    );
    assert!(index.entry(Path::new("../evil")).unwrap().unsafe_path);
    assert!(index.entry(Path::new("/abs")).unwrap().unsafe_path);
    assert_eq!(
        index.entry(Path::new("link")).unwrap().kind,
        EntryKind::Symlink
    );
    assert_eq!(
        index
            .entry(Path::new("link"))
            .unwrap()
            .link_target
            .as_deref(),
        Some(std::ffi::OsStr::new("/etc"))
    );

    let out = scratch.join("out");
    let report = extract_all(&dest, &out);
    assert_eq!(report.refused(), 2);
    assert!(!scratch.join("evil").exists());
    assert!(!scratch.join("abs").exists());
    assert!(!out.join("evil").exists());
    assert!(!out.join("abs").exists());
    assert!(!out.join("link").exists());
    assert_eq!(read(&out.join("good.txt")), b"good");

    let mut bytes = Vec::new();
    let cancel = || false;
    let error = read_entry(
        &dest,
        "../evil",
        &mut bytes,
        &ArchiveLimits::default(),
        &cancel,
    )
    .unwrap_err();
    assert!(matches!(error, ArchiveError::UnsafeEntry { .. }));
}

#[test]
fn zip_bomb_trips_the_ratio_and_leaves_nothing() {
    let scratch = Scratch::new("zip-bomb");
    let base = scratch.join("src");
    fs::create_dir_all(&base).unwrap();
    let big = base.join("big.bin");
    let file = File::create(&big).unwrap();
    file.set_len(16 << 20).unwrap();
    drop(file);

    let dest = scratch.join("bomb.zip");
    archive(ArchiveKind::Zip, &[big], &base, &dest);
    assert!(fs::metadata(&dest).unwrap().len() < 1 << 20);

    let out = scratch.join("out");
    let cancel = || false;
    let mut progress = |_progress: Progress| {};
    // A scaled-down bomb: 16 MiB stands in for gigabytes, so the floor the
    // ratios start at is scaled down with it.
    let limits = ArchiveLimits {
        ratio_floor: 1 << 20,
        ..ArchiveLimits::default()
    };
    let error = extract(
        &dest,
        &[],
        &out,
        ConflictPolicy::Skip,
        &limits,
        &cancel,
        &mut progress,
    )
    .unwrap_err();
    assert!(matches!(error, ArchiveError::Limit { .. }), "{error}");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn an_encrypted_zip_is_listed_and_refused() {
    let scratch = Scratch::new("encrypted");
    let dest = scratch.join("enc.zip");
    fs::write(&dest, ENCRYPTED_ZIP).unwrap();

    let index = index_of(&dest);
    let entry = index.entry(Path::new("secret.txt")).unwrap();
    assert!(entry.encrypted);

    let out = scratch.join("out");
    let report = extract_all(&dest, &out);
    assert_eq!(report.refused(), 1);
    assert!(!out.join("secret.txt").exists());

    let mut bytes = Vec::new();
    let cancel = || false;
    let error = read_entry(
        &dest,
        "secret.txt",
        &mut bytes,
        &ArchiveLimits::default(),
        &cancel,
    )
    .unwrap_err();
    assert!(matches!(error, ArchiveError::Encrypted { .. }));
}

#[test]
fn missing_parent_folders_are_synthesised() {
    let scratch = Scratch::new("synthesised");
    let dest = scratch.join("deep.zip");
    {
        let file = File::create(&dest).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file_with_options(SimpleFileOptions::default().name(b"a/b/c.txt"))
            .unwrap();
        zip.write_all(b"deep").unwrap();
        zip.finish().unwrap();
    }

    let index = index_of(&dest);
    assert_eq!(names(&index, ""), ["a"]);
    assert!(index.entry(Path::new("a")).unwrap().synthesised);
    assert_eq!(names(&index, "a"), ["b"]);
    assert!(index.entry(Path::new("a/b")).unwrap().synthesised);
    assert_eq!(names(&index, "a/b"), ["c.txt"]);

    // A reference scan: every folder the file needs exists, and the direct
    // children of each match the paths that have that parent.
    for entry in &index.entries {
        if let Some(parent) = path::parent(&entry.path) {
            assert!(index.entry(Path::new(parent)).is_some(), "{parent:?}");
        }
    }

    let out = scratch.join("out");
    extract_all(&dest, &out);
    assert_eq!(read(&out.join("a/b/c.txt")), b"deep");
}

#[test]
fn cancel_stops_extraction_without_a_partial_file() {
    let scratch = Scratch::new("cancel-extract");
    let base = scratch.join("src");
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut noisy = vec![0u8; 8 << 20];
    for byte in &mut noisy {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state as u8;
    }
    write(&base.join("big.bin"), &noisy);
    let dest = scratch.join("big.zip");
    archive(ArchiveKind::Zip, &[base.join("big.bin")], &base, &dest);

    let out = scratch.join("out");
    let calls = AtomicUsize::new(0);
    let cancel = || calls.fetch_add(1, Ordering::Relaxed) >= 4;
    let mut progress = |_progress: Progress| {};
    let error = extract(
        &dest,
        &[],
        &out,
        ConflictPolicy::Skip,
        &ArchiveLimits::default(),
        &cancel,
        &mut progress,
    )
    .unwrap_err();
    assert!(matches!(error, ArchiveError::Cancelled), "{error}");

    assert!(!out.join("big.bin").exists());
    for entry in fs::read_dir(&out).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !name.to_string_lossy().contains("gimbal-extract"),
            "temp file left: {name:?}"
        );
    }
}

#[test]
fn cancel_stops_creation_without_a_temp_archive() {
    let scratch = Scratch::new("cancel-create");
    let base = scratch.join("src");
    write(&base.join("big.bin"), &vec![9u8; 8 << 20]);

    let dest = scratch.join("out.zip");
    let calls = AtomicUsize::new(0);
    let cancel = || calls.fetch_add(1, Ordering::Relaxed) >= 3;
    let mut progress = |_progress: Progress| {};
    let error = create(
        ArchiveKind::Zip,
        &[base.join("big.bin")],
        &base,
        &dest,
        CreateOptions::default(),
        &cancel,
        &mut progress,
    )
    .unwrap_err();
    assert!(matches!(error, ArchiveError::Cancelled), "{error}");
    assert!(!dest.exists());
    for entry in fs::read_dir(&scratch.path).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !name.to_string_lossy().contains("gimbal-part"),
            "temp archive left: {name:?}"
        );
    }
}

#[test]
fn every_conflict_policy() {
    for policy in ["skip", "replace", "keep"] {
        let scratch = Scratch::new("conflict");
        let base = scratch.join("src");
        write(&base.join("a.txt"), b"new");
        let dest = scratch.join("out.zip");
        archive(ArchiveKind::Zip, &[base.join("a.txt")], &base, &dest);

        let out = scratch.join("out");
        fs::create_dir_all(&out).unwrap();
        write(&out.join("a.txt"), b"old");

        let cancel = || false;
        let mut progress = |_progress: Progress| {};
        let chosen = match policy {
            "skip" => ConflictPolicy::Skip,
            "replace" => ConflictPolicy::Replace,
            _ => ConflictPolicy::KeepBoth,
        };
        let report = extract(
            &dest,
            &[],
            &out,
            chosen,
            &ArchiveLimits::default(),
            &cancel,
            &mut progress,
        )
        .unwrap();

        match policy {
            "skip" => {
                assert_eq!(read(&out.join("a.txt")), b"old");
                assert!(matches!(
                    report.items[0].outcome,
                    Outcome::Skipped(SkipReason::AlreadyExists)
                ));
            }
            "replace" => assert_eq!(read(&out.join("a.txt")), b"new"),
            _ => {
                assert_eq!(read(&out.join("a.txt")), b"old");
                assert_eq!(read(&out.join("a (copy).txt")), b"new");
            }
        }
    }
}

#[test]
fn ask_can_choose_and_cancel() {
    let scratch = Scratch::new("ask");
    let base = scratch.join("src");
    write(&base.join("a.txt"), b"new");
    let dest = scratch.join("out.zip");
    archive(ArchiveKind::Zip, &[base.join("a.txt")], &base, &dest);

    let out = scratch.join("out");
    fs::create_dir_all(&out).unwrap();
    write(&out.join("a.txt"), b"old");

    let mut answer = |_entry: &Entry, _target: &Path| ConflictChoice::KeepBoth;
    let cancel = || false;
    let mut progress = |_progress: Progress| {};
    extract(
        &dest,
        &[],
        &out,
        ConflictPolicy::Ask(&mut answer),
        &ArchiveLimits::default(),
        &cancel,
        &mut progress,
    )
    .unwrap();
    assert_eq!(read(&out.join("a (copy).txt")), b"new");

    let mut answer = |_entry: &Entry, _target: &Path| ConflictChoice::Cancel;
    let error = extract(
        &dest,
        &[],
        &out,
        ConflictPolicy::Ask(&mut answer),
        &ArchiveLimits::default(),
        &cancel,
        &mut progress,
    )
    .unwrap_err();
    assert!(matches!(error, ArchiveError::Cancelled));
}

#[test]
fn the_entry_limit_is_enforced() {
    let scratch = Scratch::new("entry-limit");
    let base = scratch.join("src");
    for name in ["a", "b", "c"] {
        write(&base.join(name), b"x");
    }
    let dest = scratch.join("out.zip");
    archive(
        ArchiveKind::Zip,
        &[base.join("a"), base.join("b"), base.join("c")],
        &base,
        &dest,
    );

    let limits = ArchiveLimits {
        max_entries: 2,
        ..ArchiveLimits::default()
    };
    let cancel = || false;
    let error = list(&dest, &limits, &cancel).unwrap_err();
    assert!(matches!(error, ArchiveError::Limit { .. }));
}

#[test]
fn a_named_folder_extracts_only_its_contents() {
    let scratch = Scratch::new("only-folder");
    let base = scratch.join("src");
    write(&base.join("keep/a.txt"), b"a");
    write(&base.join("keep/deep/b.txt"), b"b");
    write(&base.join("leave/c.txt"), b"c");
    let dest = scratch.join("out.zip");
    archive(
        ArchiveKind::Zip,
        &[base.join("keep"), base.join("leave")],
        &base,
        &dest,
    );

    let out = scratch.join("out");
    let cancel = || false;
    let mut progress = |_progress: Progress| {};
    extract(
        &dest,
        &[OsString::from("keep")],
        &out,
        ConflictPolicy::Skip,
        &ArchiveLimits::default(),
        &cancel,
        &mut progress,
    )
    .unwrap();
    assert_eq!(read(&out.join("keep/a.txt")), b"a");
    assert_eq!(read(&out.join("keep/deep/b.txt")), b"b");
    assert!(!out.join("leave").exists());
}

#[test]
fn an_existing_symlink_in_the_target_is_refused() {
    let scratch = Scratch::new("symlink-target");
    let base = scratch.join("src");
    write(&base.join("link/evil.txt"), b"evil");
    let dest = scratch.join("out.zip");
    archive(ArchiveKind::Zip, &[base.join("link")], &base, &dest);

    let out = scratch.join("out");
    let outside = scratch.join("outside");
    fs::create_dir_all(&out).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, out.join("link")).unwrap();

    let report = extract_all(&dest, &out);
    assert!(report.refused() >= 1);
    assert!(!outside.join("evil.txt").exists());
}

#[test]
fn modes_keep_the_executable_bit_and_drop_specials() {
    let scratch = Scratch::new("modes");
    let base = scratch.join("src");
    let script = base.join("run.sh");
    write(&script, b"#!/bin/sh\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o4755)).unwrap();

    let dest = scratch.join("out.zip");
    archive(ArchiveKind::Zip, &[script], &base, &dest);
    assert_eq!(
        index_of(&dest)
            .entry(Path::new("run.sh"))
            .unwrap()
            .unix_mode,
        Some(0o755)
    );

    let out = scratch.join("out");
    extract_all(&dest, &out);
    let mode = fs::metadata(out.join("run.sh"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(mode & 0o111, 0o111);
    assert_eq!(mode & 0o7000, 0);
}

#[test]
fn free_archive_names_skip_existing_files_and_links() {
    let scratch = Scratch::new("free-name");
    assert_eq!(
        free_archive_name(&scratch.path, "Archive", ArchiveKind::Zip),
        scratch.join("Archive.zip")
    );
    fs::write(scratch.join("Archive.zip"), b"x").unwrap();
    assert_eq!(
        free_archive_name(&scratch.path, "Archive", ArchiveKind::Zip),
        scratch.join("Archive (2).zip")
    );
    symlink("missing", scratch.join("Archive (2).zip")).unwrap();
    assert_eq!(
        free_archive_name(&scratch.path, "Archive", ArchiveKind::Zip),
        scratch.join("Archive (3).zip")
    );
}

#[test]
fn sevenz_creation_skips_symlinks() {
    let scratch = Scratch::new("7z-symlink");
    let base = scratch.join("src");
    write(&base.join("real.txt"), b"real");
    symlink("real.txt", base.join("link")).unwrap();

    let dest = scratch.join("out.7z");
    let report = archive(
        ArchiveKind::SevenZ,
        std::slice::from_ref(&base),
        &base,
        &dest,
    );
    assert_eq!(report.skipped.len(), 1);
    assert!(report.skipped[0].path.ends_with("link"));
    assert_eq!(names(&index_of(&dest), ""), ["real.txt"]);
}

#[test]
fn a_zip_keeps_a_symlink_as_a_symlink() {
    let scratch = Scratch::new("zip-symlink");
    let base = scratch.join("src");
    write(&base.join("real.txt"), b"real");
    symlink("real.txt", base.join("link")).unwrap();
    let dest = scratch.join("out.zip");
    archive(ArchiveKind::Zip, std::slice::from_ref(&base), &base, &dest);

    let index = index_of(&dest);
    let link = index.entry(Path::new("link")).unwrap();
    assert_eq!(link.kind, EntryKind::Symlink);
    assert_eq!(
        link.link_target.as_deref(),
        Some(std::ffi::OsStr::new("real.txt"))
    );

    let out = scratch.join("out");
    let report = extract_all(&dest, &out);
    assert!(
        report
            .items
            .iter()
            .any(|item| matches!(item.outcome, Outcome::Skipped(SkipReason::Symlink)))
    );
    assert!(!out.join("link").exists());
    assert_eq!(read(&out.join("real.txt")), b"real");
}

#[test]
fn a_tar_keeps_a_symlink_as_a_symlink() {
    let scratch = Scratch::new("tar-symlink");
    let base = scratch.join("src");
    write(&base.join("real.txt"), b"real");
    symlink("real.txt", base.join("link")).unwrap();
    let dest = scratch.join("out.tar.gz");
    archive(
        ArchiveKind::TarGz,
        std::slice::from_ref(&base),
        &base,
        &dest,
    );

    let index = index_of(&dest);
    let link = index.entry(Path::new("link")).unwrap();
    assert_eq!(link.kind, EntryKind::Symlink);
    assert_eq!(
        link.link_target.as_deref(),
        Some(std::ffi::OsStr::new("real.txt"))
    );

    let out = scratch.join("out");
    let report = extract_all(&dest, &out);
    assert!(
        report
            .items
            .iter()
            .any(|item| matches!(item.outcome, Outcome::Skipped(SkipReason::Symlink)))
    );
    assert!(!out.join("link").exists());
    assert_eq!(read(&out.join("real.txt")), b"real");
}

#[test]
fn a_location_splits_at_the_first_archive_and_never_enters_a_nested_one() {
    let archives = [
        PathBuf::from("/home/k/a.zip"),
        PathBuf::from("/home/k/a.zip/b.zip"),
    ];
    let is_archive = |path: &Path| archives.iter().any(|archive| archive == path);

    assert_eq!(
        split_location(Path::new("/home/k/a.zip"), is_archive),
        Some((PathBuf::from("/home/k/a.zip"), PathBuf::new()))
    );
    assert_eq!(
        split_location(Path::new("/home/k/a.zip/docs/2024"), is_archive),
        Some((PathBuf::from("/home/k/a.zip"), PathBuf::from("docs/2024")))
    );
    assert_eq!(
        split_location(Path::new("/home/k/a.zip/docs/2024/"), is_archive),
        Some((PathBuf::from("/home/k/a.zip"), PathBuf::from("docs/2024")))
    );
    // The nested file is part of the outer archive's inner path; the walk
    // never asks whether it is an archive and never splits there.
    assert_eq!(
        split_location(Path::new("/home/k/a.zip/b.zip/x"), is_archive),
        Some((PathBuf::from("/home/k/a.zip"), PathBuf::from("b.zip/x")))
    );
    assert_eq!(
        split_location(Path::new("/home/k/a.zip/folder.zip"), is_archive),
        Some((PathBuf::from("/home/k/a.zip"), PathBuf::from("folder.zip")))
    );
    // A folder or a missing path whose name ends in .zip is not an archive.
    assert_eq!(
        split_location(Path::new("/home/k/folder.zip"), is_archive),
        None
    );
    assert_eq!(
        split_location(Path::new("/home/k/missing.zip/x"), is_archive),
        None
    );
    assert_eq!(split_location(Path::new("/home/k/plain"), is_archive), None);
    assert_eq!(split_location(Path::new("/"), is_archive), None);
}

#[test]
fn a_split_keeps_non_utf8_names_as_bytes() {
    let archive = PathBuf::from(OsString::from_vec(b"/home/k/a-\xff.zip".to_vec()));
    let path = PathBuf::from(OsString::from_vec(
        b"/home/k/a-\xff.zip/docs/\xfe.txt".to_vec(),
    ));
    let expected = archive.clone();
    assert_eq!(
        split_location(&path, |candidate| candidate == archive),
        Some((
            expected,
            PathBuf::from(OsString::from_vec(b"docs/\xfe.txt".to_vec()))
        ))
    );
}

#[test]
fn the_filesystem_wrappers_tell_an_archive_from_a_name_that_looks_like_one() {
    let scratch = Scratch::new("split-location");
    let base = scratch.join("src");
    write(&base.join("a.txt"), b"a");
    let zip = scratch.join("a.zip");
    archive(ArchiveKind::Zip, std::slice::from_ref(&base), &base, &zip);
    assert!(is_archive_file(&zip));
    assert_eq!(
        locate(&zip.join("a.txt")),
        Some((zip.clone(), PathBuf::from("a.txt")))
    );
    assert_eq!(
        split_path(&zip.join("a.txt")),
        Some((zip.clone(), PathBuf::from("a.txt")))
    );

    // A symlink to an archive is browsed like the archive (Claude's review).
    let link = scratch.join("link.zip");
    std::os::unix::fs::symlink(&zip, &link).unwrap();
    assert!(is_archive_file(&link));
    assert_eq!(
        locate(&link.join("a.txt")),
        Some((link.clone(), PathBuf::from("a.txt")))
    );

    let folder = scratch.join("folder.zip");
    fs::create_dir_all(&folder).unwrap();
    assert!(!is_archive_file(&folder));
    assert_eq!(locate(&folder), None);
    assert_eq!(split_path(&folder), None);

    let plain = scratch.join("plain.zip");
    write(&plain, b"not a zip");
    assert!(!is_archive_file(&plain));
    assert_eq!(locate(&plain), None);
    // The first regular file still marks a through-location, even when the
    // archive is damaged: the view shows A1's error sentence there.
    assert_eq!(
        split_path(&plain.join("inside")),
        Some((plain, PathBuf::from("inside")))
    );
}

#[test]
fn a_dot_slash_root_entry_is_the_root_not_a_refused_entry() {
    // P2bf live run: `tar czf a.tar.gz -C dir .` stores `./` first, and every
    // extract reported it as "stored with a path outside the archive".
    let scratch = Scratch::new("dot-slash-root");
    let path = scratch.join("dot.tar");
    {
        let file = File::create(&path).unwrap();
        let mut builder = Builder::new(file);
        let mut root = Header::new_gnu();
        root.set_entry_type(EntryType::Directory);
        root.set_size(0);
        root.set_mode(0o755);
        root.set_mtime(0);
        root.as_old_mut().name[..2].copy_from_slice(b"./");
        root.set_cksum();
        builder.append(&root, &[][..]).unwrap();
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(2);
        header.set_mode(0o644);
        header.set_mtime(0);
        builder
            .append_data(&mut header, "./a.txt", &b"ok"[..])
            .unwrap();
        builder.finish().unwrap();
    }

    let index = index_of(&path);
    let names: Vec<_> = index
        .children("")
        .iter()
        .map(|entry| entry.name().to_os_string())
        .collect();
    assert_eq!(names, vec![OsString::from("a.txt")]);

    let out = scratch.join("out");
    let report = extract_all(&path, &out);
    assert_eq!(report.refused(), 0, "{:?}", report.items);
    assert_eq!(read(&out.join("a.txt")), b"ok");
}

#[test]
fn a_zip_time_is_the_local_wall_clock() {
    // P2bg review: Info-ZIP, Windows and 7-Zip write a zip entry's time as the
    // local clock. A1 read it as UTC, five hours off on Kyle's desktop.
    let scratch = Scratch::new("zip-local-time");
    let dest = scratch.join("made-elsewhere.zip");
    {
        let file = File::create(&dest).unwrap();
        let mut zip = ZipWriter::new(file);
        let time = zip::DateTime::from_date_and_time(2026, 11, 29, 13, 44, 0).unwrap();
        zip.start_file_with_options(
            SimpleFileOptions::default()
                .name(&b"a.txt"[..])
                .last_modified_time(time),
        )
        .unwrap();
        zip.write_all(b"a").unwrap();
        zip.finish().unwrap();
    }
    let index = index_of(&dest);
    let modified = index.entry(Path::new("a.txt")).unwrap().modified.unwrap();
    let seconds = modified
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let local = glib::DateTime::from_unix_local(seconds).unwrap();
    assert_eq!(
        (local.year(), local.month(), local.day_of_month()),
        (2026, 11, 29)
    );
    assert_eq!((local.hour(), local.minute(), local.second()), (13, 44, 0));
}

#[test]
fn every_created_format_keeps_a_files_time() {
    let scratch = Scratch::new("time-round-trip");
    let base = scratch.join("src");
    let file = base.join("dated.txt");
    write(&file, b"dated");
    // An even second, because DOS time has two-second resolution.
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_995_840);
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(when)
        .unwrap();
    for kind in [
        ArchiveKind::Zip,
        ArchiveKind::SevenZ,
        ArchiveKind::TarGz,
        ArchiveKind::TarXz,
    ] {
        let dest = scratch.join(format!("dated.{}", kind.extension()));
        archive(kind, std::slice::from_ref(&file), &base, &dest);
        let index = index_of(&dest);
        let modified = index.entry(Path::new("dated.txt")).unwrap().modified;
        assert_eq!(modified, Some(when), "{kind:?}");
    }
}
