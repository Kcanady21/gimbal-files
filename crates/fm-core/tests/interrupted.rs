// SPDX-License-Identifier: GPL-3.0-or-later
//! Jobs stopped part way (P2bn): a child process copies, moves or deletes and
//! is stopped (`std::process::exit`, which runs no cleanup) in the middle; another child then resumes the job or
//! cleans up after it from the journal the first one left.
//!
//! Everything lives under `/tmp/gimbal-p2bn-*` (btrfs on Gimbal OS) and
//! `/dev/shm/gimbal-p2bn-*` (tmpfs): two filesystems, as a second drive is.
//! Each child gets `XDG_DATA_HOME` and `XDG_STATE_HOME` inside the scratch
//! folder, so the Trash and the journals are scratch ones, never Kyle's.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use fm_core::admin::Scope;
use fm_core::fileops::journal::{self, ItemState, JobItem, JobKind, JobRecord};
use fm_core::fileops::{Decisions, FileOperations, Report, Request};

const ROLE: &str = "GIMBAL_P2BN_ROLE";
const HOME: &str = "GIMBAL_P2BN_HOME";
const DRIVE: &str = "GIMBAL_P2BN_DRIVE";
const MIB: u64 = 1 << 20;

struct Scratch {
    home: PathBuf,
    drive: PathBuf,
}

impl Scratch {
    /// `None` (the test is skipped) when `/dev/shm` isn't another filesystem.
    fn new(test: &str) -> Option<Self> {
        let tag = format!("gimbal-p2bn-{test}-{}", std::process::id());
        let home = std::env::temp_dir().join(&tag);
        let drive = PathBuf::from("/dev/shm").join(&tag);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&drive);
        fs::create_dir_all(home.join("data")).ok()?;
        fs::create_dir_all(home.join("state")).ok()?;
        fs::create_dir_all(&drive).ok()?;
        let scratch = Self { home, drive };
        if fs::metadata(&scratch.home).ok()?.dev() == fs::metadata(&scratch.drive).ok()?.dev() {
            eprintln!("skipped: /tmp and /dev/shm are one filesystem here");
            return None;
        }
        Some(scratch)
    }

    fn jobs(&self) -> PathBuf {
        self.home.join("state/gimbal-files/jobs")
    }

    /// Run one role of this test binary as a child with the scratch XDG dirs.
    fn child(&self, test: &str, role: &str) -> std::process::Output {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored", "--nocapture"])
            .env(ROLE, role)
            .env(HOME, &self.home)
            .env(DRIVE, &self.drive)
            .env("GIO_USE_VFS", "local")
            .env("GIMBAL_LOG", "1")
            .env("XDG_DATA_HOME", self.home.join("data"))
            .env("XDG_STATE_HOME", self.home.join("state"))
            .output()
            .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
        let _ = fs::remove_dir_all(&self.drive);
    }
}

fn pattern(len: u64) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn role() -> Option<(String, PathBuf, PathBuf)> {
    Some((
        std::env::var(ROLE).ok()?,
        PathBuf::from(std::env::var_os(HOME)?),
        PathBuf::from(std::env::var_os(DRIVE)?),
    ))
}

fn operations() -> FileOperations {
    FileOperations::new().with_journal_dir(journal::default_dir().expect("a state dir"))
}

/// Run `request`, stopping the process once `abort_after` bytes are done.
fn run_and_abort(request: Request, abort_after: u64) -> ! {
    let mut operations = operations();
    let plan = operations.plan(&request);
    let decisions = Decisions::from_plan(&plan);
    let _ = operations.execute(&plan, &decisions, &gio::Cancellable::new(), |progress| {
        if progress.bytes_done >= abort_after {
            // A kill or a power cut: no cleanup runs. `exit` runs no
            // destructors and, unlike `abort`, leaves no core dump.
            std::process::exit(86);
        }
    });
    panic!("the job finished before the abort point");
}

/// Resume (or clean up after) the one interrupted job.
fn finish_interrupted(clean_up: bool) {
    let report = finished_report(clean_up);
    assert!(report.all_succeeded(), "{:?}", report.lines());
}

/// Resume the one interrupted job, which must refuse, and print why.
fn finish_refused() {
    let report = finished_report(false);
    assert!(!report.all_succeeded(), "{:?}", report.lines());
}

fn finished_report(clean_up: bool) -> Report {
    let jobs = journal::interrupted_jobs(&journal::default_dir().unwrap());
    assert_eq!(jobs.len(), 1, "one interrupted job: {jobs:?}");
    let journal = jobs[0].path.clone();
    let request = match clean_up {
        true => Request::CleanUpJob { journal },
        false => Request::ResumeJob { journal },
    };
    let mut operations = operations();
    let plan = operations.plan(&request);
    assert!(plan.problem().is_none(), "{:?}", plan.problem());
    let report = operations
        .execute(
            &plan,
            &Decisions::from_plan(&plan),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(
        names(&journal::default_dir().unwrap()).is_empty(),
        "the journal and its note are gone afterwards"
    );
    report
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// A copy killed part way, then resumed
// ---------------------------------------------------------------------------

#[test]
fn a_copy_killed_part_way_is_resumed_from_where_it_stopped() {
    let Some(scratch) = Scratch::new("copy") else {
        return;
    };
    let src = scratch.drive.join("big.bin");
    fs::write(&src, pattern(200 * MIB)).unwrap();
    fs::create_dir_all(scratch.home.join("dest")).unwrap();

    let killed = scratch.child("child_copy", "kill");
    assert!(!killed.status.success(), "the child was killed");
    let dest = scratch.home.join("dest");
    assert_eq!(
        names(&dest),
        [".big.bin.gimbal-part"],
        "only the hidden partial"
    );
    let partial = fs::metadata(dest.join(".big.bin.gimbal-part"))
        .unwrap()
        .len();
    assert!((50 * MIB..200 * MIB).contains(&partial), "{partial}");
    let journals = names(&scratch.jobs());
    assert_eq!(
        journals
            .iter()
            .filter(|name| name.ends_with(".toml"))
            .count(),
        1,
        "the journal stayed: {journals:?}"
    );

    let resumed = scratch.child("child_copy", "resume");
    let log = String::from_utf8_lossy(&resumed.stderr).into_owned();
    assert!(resumed.status.success(), "{log}");
    assert!(
        log.contains(&format!("from {partial} bytes")),
        "it started over instead of continuing: {log}"
    );
    assert_eq!(names(&dest), ["big.bin"]);
    assert!(fs::read(dest.join("big.bin")).unwrap() == pattern(200 * MIB));
    assert!(src.exists(), "a copy keeps its source");
}

#[test]
#[ignore = "a child of a_copy_killed_part_way_is_resumed_from_where_it_stopped"]
fn child_copy() {
    let Some((role, home, drive)) = role() else {
        panic!("only runs as a child");
    };
    match role.as_str() {
        "kill" => run_and_abort(
            Request::Copy {
                paths: vec![drive.join("big.bin")],
                to: home.join("dest"),
                scope: Scope::User,
                target_scope: Scope::User,
                helper: false,
            },
            60 * MIB,
        ),
        _ => finish_interrupted(false),
    }
}

// ---------------------------------------------------------------------------
// A delete from another drive killed mid-copy: Clean Up, and Resume
// ---------------------------------------------------------------------------

#[test]
fn a_delete_killed_mid_copy_leaves_nothing_in_the_trash_and_cleans_up() {
    let Some(scratch) = Scratch::new("trash") else {
        return;
    };
    let src = scratch.drive.join("video.mkv");
    fs::write(&src, pattern(120 * MIB)).unwrap();

    let killed = scratch.child("child_trash", "kill");
    assert!(!killed.status.success());
    let trash = scratch.home.join("data/Trash");
    assert!(
        names(&trash.join("files")).is_empty(),
        "the Trash lists nothing"
    );
    assert_eq!(
        names(&trash.join(".gimbal-part")).len(),
        1,
        "the staging copy"
    );
    assert!(src.exists(), "the original is untouched");

    let cleaned = scratch.child("child_trash", "clean");
    assert!(
        cleaned.status.success(),
        "{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(names(&trash.join(".gimbal-part")).is_empty());
    assert!(
        names(&trash.join("info")).is_empty(),
        "the reservation went"
    );
    assert!(names(&trash.join("files")).is_empty());
    assert!(fs::read(&src).unwrap() == pattern(120 * MIB));
}

#[test]
fn a_delete_killed_mid_copy_is_resumed_into_the_trash() {
    let Some(scratch) = Scratch::new("trash-resume") else {
        return;
    };
    let src = scratch.drive.join("video.mkv");
    fs::write(&src, pattern(120 * MIB)).unwrap();
    assert!(!scratch.child("child_trash", "kill").status.success());

    let resumed = scratch.child("child_trash", "resume");
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let trash = scratch.home.join("data/Trash");
    assert_eq!(names(&trash.join("files")), ["video.mkv"]);
    assert_eq!(names(&trash.join("info")), ["video.mkv.trashinfo"]);
    assert!(fs::read(trash.join("files/video.mkv")).unwrap() == pattern(120 * MIB));
    assert!(!src.exists(), "removed after the checked copy");
}

#[test]
#[ignore = "a child of the delete tests"]
fn child_trash() {
    let Some((role, _home, drive)) = role() else {
        panic!("only runs as a child");
    };
    match role.as_str() {
        "kill" => run_and_abort(
            Request::Trash {
                paths: vec![drive.join("video.mkv")],
                scope: Scope::User,
            },
            40 * MIB,
        ),
        "clean" => finish_interrupted(true),
        _ => finish_interrupted(false),
    }
}

// ---------------------------------------------------------------------------
// A move stopped after its copy, and one stopped while removing
// ---------------------------------------------------------------------------

#[test]
fn a_move_stopped_after_its_copy_finishes_the_checked_removal() {
    let Some(scratch) = Scratch::new("move") else {
        return;
    };
    // Two moves as a stopped process would have left them: one whose copy
    // was complete (`copied`), one whose originals were half removed
    // (`removing`).
    let copied_src = scratch.drive.join("photos");
    let copied_dst = scratch.home.join("dest/photos");
    let removing_src = scratch.drive.join("music");
    let removing_dst = scratch.home.join("dest/music");
    for (src, dst) in [(&copied_src, &copied_dst), (&removing_src, &removing_dst)] {
        for root in [src, dst] {
            fs::create_dir_all(root.join("sub")).unwrap();
            fs::write(root.join("a.txt"), b"alpha").unwrap();
            fs::write(root.join("sub/b.txt"), b"beta").unwrap();
        }
    }
    fs::remove_file(removing_src.join("a.txt")).unwrap();
    let item = |src: &Path, dst: &Path, state| {
        let mut item = JobItem::new(src.to_path_buf(), Some(dst.to_path_buf()));
        item.state = state;
        item
    };
    let mut record = JobRecord::new(
        JobKind::Move,
        Some(scratch.home.join("dest")),
        vec![
            item(&copied_src, &copied_dst, ItemState::Copied),
            item(&removing_src, &removing_dst, ItemState::Removing),
        ],
    );
    // Written by "another process": a different id mark.
    record.id = "1-pstopped-0".to_string();
    fs::create_dir_all(scratch.jobs()).unwrap();
    fs::write(scratch.jobs().join("stopped.toml"), record.to_toml()).unwrap();

    let resumed = scratch.child("child_move", "resume");
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(!copied_src.exists() && !removing_src.exists());
    for dst in [&copied_dst, &removing_dst] {
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(dst.join("sub/b.txt")).unwrap(), b"beta");
    }
}

#[test]
#[ignore = "a child of a_move_stopped_after_its_copy_finishes_the_checked_removal"]
fn child_move() {
    assert!(role().is_some(), "only runs as a child");
    finish_interrupted(false);
}

// ---------------------------------------------------------------------------
// Files edited between the stop and the resume: nothing edited is ever lost
// ---------------------------------------------------------------------------

/// Overwrite the first bytes of a file in place: its size stays the same, as
/// an edited database, disk image or saved game's does.
fn edit_in_place(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    // A time of its own, even on a filesystem with coarse ones.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn a_moves_original_edited_after_the_stop_is_copied_with_its_edit() {
    let Some(scratch) = Scratch::new("edited") else {
        return;
    };
    let src = scratch.drive.join("disk.img");
    fs::write(&src, pattern(64 * MIB)).unwrap();
    fs::create_dir_all(scratch.home.join("dest")).unwrap();
    assert!(!scratch.child("child_edited", "kill").status.success());
    edit_in_place(&src, b"my latest work");

    let resumed = scratch.child("child_edited", "resume");
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let mut wanted = pattern(64 * MIB);
    wanted[..14].copy_from_slice(b"my latest work");
    assert!(fs::read(scratch.home.join("dest/disk.img")).unwrap() == wanted);
    assert!(!src.exists(), "moved");
}

#[test]
#[ignore = "a child of a_moves_original_edited_after_the_stop_is_copied_with_its_edit"]
fn child_edited() {
    let Some((role, home, drive)) = role() else {
        panic!("only runs as a child");
    };
    match role.as_str() {
        "kill" => run_and_abort(
            Request::Move {
                paths: vec![drive.join("disk.img")],
                to: home.join("dest"),
                scope: Scope::User,
                target_scope: Scope::User,
            },
            24 * MIB,
        ),
        _ => finish_interrupted(false),
    }
}

/// A stopped job as another process would have left it: one item.
fn leave_stopped_job(scratch: &Scratch, kind: JobKind, item: JobItem) {
    let mut record = JobRecord::new(kind, Some(scratch.home.join("dest")), vec![item]);
    record.id = "1-pstopped-0".to_string();
    fs::create_dir_all(scratch.jobs()).unwrap();
    fs::write(scratch.jobs().join("stopped.toml"), record.to_toml()).unwrap();
}

fn refused(scratch: &Scratch, why: &str) {
    let resumed = scratch.child("child_refused", "resume");
    let log = String::from_utf8_lossy(&resumed.stderr);
    assert!(resumed.status.success(), "{log}");
    assert!(log.contains(why), "{log}");
}

#[test]
#[ignore = "a child of the tests whose resume must refuse"]
fn child_refused() {
    assert!(role().is_some(), "only runs as a child");
    finish_refused();
}

#[test]
fn a_moves_finished_files_that_were_edited_since_are_kept_on_both_sides() {
    // Which side was edited, and whether the file is a small or a big one.
    for (name, edit_the_copy, size) in [
        ("small-original", false, 1000),
        ("small-copy", true, 1000),
        ("big-original", false, 3 * MIB),
        ("big-copy", true, 3 * MIB),
    ] {
        let Some(scratch) = Scratch::new(name) else {
            return;
        };
        let (src, dst) = (scratch.drive.join("notes"), scratch.home.join("dest/notes"));
        for root in [&src, &dst] {
            fs::create_dir_all(root).unwrap();
        }
        fs::write(src.join("a.txt"), pattern(size)).unwrap();
        fs::write(src.join("b.txt"), b"not copied yet").unwrap();
        // The finished copy, with its original's time as a real one has.
        fs::write(dst.join("a.txt"), pattern(size)).unwrap();
        let time = fs::metadata(src.join("a.txt")).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(dst.join("a.txt"))
            .unwrap()
            .set_modified(time)
            .unwrap();
        let (edited, other) = match edit_the_copy {
            true => (dst.join("a.txt"), src.join("a.txt")),
            false => (src.join("a.txt"), dst.join("a.txt")),
        };
        edit_in_place(&edited, b"edited");
        let mut item = JobItem::new(src.clone(), Some(dst.clone()));
        item.state = ItemState::Copying;
        leave_stopped_job(&scratch, JobKind::Move, item);

        refused(&scratch, "no longer match");
        assert!(fs::read(&edited).unwrap().starts_with(b"edited"), "{name}");
        assert!(fs::read(&other).unwrap() == pattern(size), "{name}");
        assert_eq!(fs::read(src.join("b.txt")).unwrap(), b"not copied yet");
    }
}

#[test]
fn a_move_never_removes_an_original_edited_after_its_copy_was_complete() {
    let Some(scratch) = Scratch::new("copied-edited") else {
        return;
    };
    let (src, dst) = (scratch.drive.join("a.db"), scratch.home.join("dest/a.db"));
    fs::create_dir_all(scratch.home.join("dest")).unwrap();
    fs::write(&dst, pattern(5000)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&src, pattern(5000)).unwrap();
    edit_in_place(&src, b"edited");
    let mut item = JobItem::new(src.clone(), Some(dst.clone()));
    item.state = ItemState::Copied;
    leave_stopped_job(&scratch, JobKind::Move, item);

    refused(&scratch, "both are kept");
    assert!(fs::read(&src).unwrap().starts_with(b"edited"));
    assert!(fs::read(&dst).unwrap() == pattern(5000));
}

#[test]
fn a_trash_copy_that_may_be_the_only_one_left_is_never_discarded() {
    let Some(scratch) = Scratch::new("trash-only-copy") else {
        return;
    };
    // The delete had begun removing the originals (a.txt is gone), and what
    // was left was edited before the resume.
    let src = scratch.drive.join("papers");
    let trash = scratch.home.join("data/Trash");
    let entry = trash.join("files/papers");
    let info = trash.join("info/papers.trashinfo");
    for folder in [&src, &entry, &trash.join("info")] {
        fs::create_dir_all(folder).unwrap();
    }
    fs::write(entry.join("a.txt"), b"the only copy").unwrap();
    fs::write(entry.join("b.txt"), b"beta").unwrap();
    fs::write(
        &info,
        "[Trash Info]\nPath=/x\nDeletionDate=2026-12-22T10:00:00\n",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(src.join("b.txt"), b"edit").unwrap();
    let mut item = JobItem::new(src.clone(), Some(entry.clone()));
    item.state = ItemState::Removing;
    item.trash_info = Some(info.clone());
    item.staging = Some(trash.join(".gimbal-part/papers"));
    leave_stopped_job(&scratch, JobKind::Trash, item);

    refused(&scratch, "both are kept");
    assert_eq!(fs::read(entry.join("a.txt")).unwrap(), b"the only copy");
    assert!(info.exists(), "the Trash still lists it");
    assert_eq!(fs::read(src.join("b.txt")).unwrap(), b"edit");
}

#[test]
fn a_file_with_the_longest_name_moves_to_another_drive() {
    let Some(scratch) = Scratch::new("long-name") else {
        return;
    };
    let name = format!("{}.txt", "n".repeat(251));
    fs::write(scratch.drive.join(&name), b"long").unwrap();
    let dest = scratch.home.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let request = Request::Move {
        paths: vec![scratch.drive.join(&name)],
        to: dest.clone(),
        scope: Scope::User,
        target_scope: Scope::User,
    };
    let mut operations = FileOperations::new();
    let plan = operations.plan(&request);
    let report = operations
        .execute(
            &plan,
            &Decisions::from_plan(&plan),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(names(&dest), [name.as_str()]);
    assert!(names(&scratch.drive).is_empty());
}

// ---------------------------------------------------------------------------
// A folder copy killed part way: Clean Up keeps finished files only
// ---------------------------------------------------------------------------

#[test]
fn clean_up_after_a_folder_copy_removes_only_the_partial_file() {
    let Some(scratch) = Scratch::new("folder") else {
        return;
    };
    let src = scratch.drive.join("album");
    fs::create_dir_all(src.join("empty-later")).unwrap();
    fs::write(src.join("a.flac"), pattern(10 * MIB)).unwrap();
    fs::write(src.join("b.flac"), pattern(100 * MIB)).unwrap();
    fs::write(src.join("c.flac"), pattern(10 * MIB)).unwrap();
    fs::create_dir_all(scratch.home.join("dest")).unwrap();

    assert!(!scratch.child("child_folder", "kill").status.success());
    let copy = scratch.home.join("dest/album");
    let partials: Vec<String> = names(&copy)
        .into_iter()
        .filter(|name| name.ends_with(".gimbal-part"))
        .collect();
    assert_eq!(partials.len(), 1, "{:?}", names(&copy));

    let cleaned = scratch.child("child_folder", "clean");
    assert!(
        cleaned.status.success(),
        "{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    let left = names(&copy);
    assert!(
        left.iter().all(|name| !name.ends_with(".gimbal-part")),
        "{left:?}"
    );
    for name in &left {
        // Whatever stayed is a finished copy, byte for byte.
        let path = copy.join(name);
        if path.is_file() {
            assert_eq!(fs::read(&path).unwrap(), fs::read(src.join(name)).unwrap());
        }
    }
    assert!(src.join("b.flac").exists(), "the originals stay");
}

#[test]
#[ignore = "a child of clean_up_after_a_folder_copy_removes_only_the_partial_file"]
fn child_folder() {
    let Some((role, home, drive)) = role() else {
        panic!("only runs as a child");
    };
    match role.as_str() {
        "kill" => run_and_abort(
            Request::Copy {
                paths: vec![drive.join("album")],
                to: home.join("dest"),
                scope: Scope::User,
                target_scope: Scope::User,
                helper: false,
            },
            50 * MIB,
        ),
        _ => finish_interrupted(true),
    }
}
