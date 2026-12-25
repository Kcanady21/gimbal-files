// SPDX-License-Identifier: GPL-3.0-or-later
//! The Dec 24, 2026 review's problems (`docs/notes/review-dec24.md`), one
//! section each.
//!
//! Every test runs itself again as a child whose `HOME`, `XDG_DATA_HOME` and
//! `XDG_STATE_HOME` are inside a scratch folder under `/tmp/gimbal-*`, so the
//! Trash and the journals it uses are never Kyle's. "The other drive" is
//! `/dev/shm`, another filesystem.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gio::prelude::*;

use fm_core::admin::Scope;
use fm_core::fileops::journal::{self, ItemState, JobItem, JobKind, JobRecord};
use fm_core::fileops::{
    Conflict, Decision, Decisions, FileOperations, ItemOutcome, Plan, Report, Request,
};

const CHILD: &str = "GIMBAL_REVIEW24_CHILD";
const ROLE: &str = "GIMBAL_REVIEW24_ROLE";

/// A child's scratch folders.
struct Dirs {
    /// On btrfs on Gimbal OS, with the home folder and its Trash.
    near: PathBuf,
    /// The other drive.
    far: PathBuf,
    /// What this process is to do, when the test started it with
    /// `another_process`.
    role: Option<String>,
}

impl Dirs {
    /// Run this test again in another process with the same folders and
    /// `role`, as a process that stops part way does.
    fn another_process(&self, test: &str, role: &str) -> std::process::Output {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(ROLE, role)
            .output()
            .unwrap()
    }

    fn jobs(&self) -> PathBuf {
        self.near.join("home/.local/state/gimbal-files/jobs")
    }

    fn trashed(&self) -> Vec<String> {
        names(&self.near.join("home/.local/share/Trash/files"))
    }
}

/// Run `body` in a child of this test, with scratch folders of its own.
fn isolated(test: &str, body: impl FnOnce(&Dirs)) {
    if let Some(near) = std::env::var_os(CHILD) {
        let near = PathBuf::from(near);
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(home.starts_with(&near), "HOME must be scratch");
        let far = Path::new("/dev/shm").join(near.file_name().unwrap());
        let role = std::env::var(ROLE).ok();
        body(&Dirs { near, far, role });
        return;
    }
    // Short enough for a socket's address, 108 bytes at most.
    let tag = format!("gimbal-review24-{}-{test:.40}", std::process::id());
    let (near, far) = (
        std::env::temp_dir().join(&tag),
        Path::new("/dev/shm").join(&tag),
    );
    let remove = || {
        for folder in [&near, &far] {
            // Some tests leave folders nothing can be removed from.
            let _ = Command::new("chmod")
                .args(["-R", "u+rwx"])
                .arg(folder)
                .output();
            let _ = fs::remove_dir_all(folder);
        }
    };
    remove();
    fs::create_dir_all(near.join("home/.local/share")).unwrap();
    fs::create_dir_all(near.join("home/.local/state")).unwrap();
    fs::create_dir_all(&far).unwrap();
    let two_drives = fs::metadata(&near).unwrap().dev() != fs::metadata(&far).unwrap().dev();
    assert!(two_drives, "/tmp and /dev/shm are one filesystem here");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, &near)
        .env("GIO_USE_VFS", "local")
        .env("HOME", near.join("home"))
        .env("XDG_DATA_HOME", near.join("home/.local/share"))
        .env("XDG_STATE_HOME", near.join("home/.local/state"))
        .output()
        .unwrap();
    remove();
    assert!(
        output.status.success(),
        "{test} failed\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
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

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn copy(paths: Vec<PathBuf>, to: &Path) -> Request {
    Request::Copy {
        paths,
        to: to.to_path_buf(),
        scope: Scope::User,
        target_scope: Scope::User,
        helper: false,
    }
}

fn mv(paths: Vec<PathBuf>, to: &Path) -> Request {
    Request::Move {
        paths,
        to: to.to_path_buf(),
        scope: Scope::User,
        target_scope: Scope::User,
    }
}

fn copy_or_move(is_move: bool, paths: Vec<PathBuf>, to: &Path) -> Request {
    if is_move {
        mv(paths, to)
    } else {
        copy(paths, to)
    }
}

/// Every question of `plan` answered with `decision`.
fn all(plan: &Plan, decision: Decision) -> Decisions {
    let mut decisions = Decisions::from_plan(plan);
    if let Some(item) = decisions.next_unanswered().cloned() {
        decisions.answer(item, decision, true);
    }
    decisions
}

fn run(operations: &mut FileOperations, request: &Request, decision: Decision) -> Report {
    let plan = operations.plan(request);
    assert_eq!(plan.problem(), None);
    let decisions = all(&plan, decision);
    operations
        .execute(&plan, &decisions, &gio::Cancellable::new(), |_| {})
        .unwrap()
}

/// Run a job nothing may ask about or refuse.
fn succeed(operations: &mut FileOperations, request: &Request) -> Report {
    let report = run(operations, request, Decision::Cancel);
    assert!(report.all_succeeded(), "{:?}", report.lines());
    report
}

fn undo(operations: &mut FileOperations) {
    let report = run(operations, &Request::Undo, Decision::Cancel);
    assert!(report.all_succeeded(), "{:?}", report.lines());
}

// ---------------------------------------------------------------------------
// 2. Replace trashes the thing being moved
// ---------------------------------------------------------------------------

/// `up/Project/Project` copied or moved to `up`: the folder in the way holds
/// the one being moved.
#[test]
fn replace_never_trashes_the_folder_that_holds_the_source() {
    isolated(
        "replace_never_trashes_the_folder_that_holds_the_source",
        |dirs| {
            for is_move in [false, true] {
                let up = dirs.near.join(format!("up-{is_move}"));
                write(&up.join("Project/keep.txt"), "keep");
                write(&up.join("Project/Project/inner.txt"), "inner");
                write(&up.join("Project/other.txt"), "other");
                write(&up.join("other.txt"), "old");
                let sources = vec![up.join("Project/Project"), up.join("Project/other.txt")];
                let request = copy_or_move(is_move, sources, &up);

                // An agent or the CLI never answers, so it gets the refusal.
                let mut operations = FileOperations::new();
                let plan = operations.plan(&request);
                assert!(plan.lines()[1].contains("holds"), "{:?}", plan.lines());
                assert!(
                    operations
                        .execute(
                            &plan,
                            &Decisions::from_plan(&plan),
                            &gio::Cancellable::new(),
                            |_| {}
                        )
                        .is_err()
                );

                // Replace for all files: refused for this one, done for the other.
                let report = run(&mut operations, &request, Decision::Replace);
                match &report.items[0].outcome {
                    ItemOutcome::Refused(why) => assert!(why.contains("holds"), "{why}"),
                    other => panic!("{other:?}"),
                }
                assert_eq!(report.items[1].outcome, ItemOutcome::Done);
                assert_eq!(read(&up.join("Project/Project/inner.txt")), "inner");
                assert_eq!(read(&up.join("Project/keep.txt")), "keep");
                assert_eq!(read(&up.join("other.txt")), "other");
                assert!(!dirs.trashed().contains(&"Project".to_string()));

                // Keep Both still works.
                let request = copy_or_move(is_move, vec![up.join("Project/Project")], &up);
                let report = run(&mut operations, &request, Decision::KeepBoth);
                assert!(report.all_succeeded(), "{:?}", report.lines());
                assert_eq!(read(&up.join("Project (copy)/inner.txt")), "inner");
                undo(&mut operations);
                assert_eq!(read(&up.join("Project/Project/inner.txt")), "inner");
            }
        },
    );
}

/// The folder in the way of one item may also hold another one of the job.
#[test]
fn replace_never_trashes_another_source_of_the_job() {
    isolated("replace_never_trashes_another_source_of_the_job", |dirs| {
        let up = dirs.near.join("up");
        write(&up.join("Project/work.txt"), "work");
        write(&dirs.near.join("new/Project/new.txt"), "new");
        let sources = vec![dirs.near.join("new/Project"), up.join("Project/work.txt")];
        let report = run(
            &mut FileOperations::new(),
            &mv(sources, &up),
            Decision::Replace,
        );
        assert!(matches!(report.items[0].outcome, ItemOutcome::Refused(_)));
        assert_eq!(report.items[1].outcome, ItemOutcome::Done);
        assert_eq!(read(&up.join("work.txt")), "work");
        assert_eq!(read(&dirs.near.join("new/Project/new.txt")), "new");
    });
}

/// An item reached through a linked folder, copied or moved to the folder it
/// is really in: the same folder, not a conflict.
#[test]
fn a_linked_folder_is_the_folder_it_leads_to() {
    isolated("a_linked_folder_is_the_folder_it_leads_to", |dirs| {
        let (real, link) = (dirs.near.join("real"), dirs.near.join("link"));
        write(&real.join("only.txt"), "the only copy");
        symlink(&real, &link).unwrap();
        let mut operations = FileOperations::new();
        let plan = operations.plan(&mv(vec![link.join("only.txt")], &real));
        assert_eq!(plan.steps()[0].conflict, Some(Conflict::AlreadyThere));
        succeed(&mut operations, &copy(vec![link.join("only.txt")], &real));
        assert_eq!(names(&real), ["only (copy).txt", "only.txt"]);
        assert_eq!(read(&real.join("only.txt")), "the only copy");
        assert!(dirs.trashed().is_empty());
    });
}

/// Replace, but the item went away after the questions: the old target stays.
#[test]
fn nothing_is_trashed_for_a_source_that_is_gone() {
    isolated("nothing_is_trashed_for_a_source_that_is_gone", |dirs| {
        for is_move in [false, true] {
            let to = if is_move { &dirs.far } else { &dirs.near }.join("to");
            write(&dirs.near.join("a.txt"), "new");
            write(&to.join("a.txt"), "old");
            let mut operations = FileOperations::new();
            let request = copy_or_move(is_move, vec![dirs.near.join("a.txt")], &to);
            let plan = operations.plan(&request);
            fs::remove_file(dirs.near.join("a.txt")).unwrap();
            let report = operations
                .execute(
                    &plan,
                    &all(&plan, Decision::Replace),
                    &gio::Cancellable::new(),
                    |_| {},
                )
                .unwrap();
            assert!(matches!(report.items[0].outcome, ItemOutcome::Failed(_)));
            assert_eq!(read(&to.join("a.txt")), "old");
            assert!(dirs.trashed().is_empty());
        }
    });
}

/// `photos/photos.zip` extracted beside `photos`: Replace would trash the
/// archive with the folder.
#[test]
fn extract_never_replaces_the_folder_that_holds_the_archive() {
    isolated(
        "extract_never_replaces_the_folder_that_holds_the_archive",
        |dirs| {
            let photos = dirs.near.join("photos");
            write(&photos.join("a.jpg"), "a");
            let mut operations = FileOperations::new();
            succeed(
                &mut operations,
                &Request::Compress {
                    paths: vec![photos.clone()],
                    name: "photos.zip".into(),
                    kind: fm_core::archive::ArchiveKind::Zip,
                    scope: Scope::User,
                },
            );
            fs::rename(dirs.near.join("photos.zip"), photos.join("photos.zip")).unwrap();
            let request = Request::Extract {
                archive: photos.join("photos.zip"),
                entries: Vec::new(),
                to: dirs.near.clone(),
                wrap: None,
                scope: Scope::User,
            };
            let report = run(&mut operations, &request, Decision::Replace);
            assert!(matches!(report.items[0].outcome, ItemOutcome::Refused(_)));
            assert!(photos.join("photos.zip").is_file());
            assert!(dirs.trashed().is_empty());
        },
    );
}

// ---------------------------------------------------------------------------
// 3. A file saved at the end of a move between drives
// ---------------------------------------------------------------------------

/// One file saved into the folder at different moments around the end of a
/// move between drives: it is always in one of the two places, and the job
/// never says "moved" when it stayed behind. The unit test
/// `a_removal_leaves_whatever_the_check_didnt_see` has the same without timing.
#[test]
fn a_file_saved_while_a_move_ends_is_never_lost() {
    isolated("a_file_saved_while_a_move_ends_is_never_lost", |dirs| {
        for step in 0..40u64 {
            let source = dirs.near.join(format!("run-{step}/project"));
            let target = dirs.far.join(format!("run-{step}"));
            fs::create_dir_all(&target).unwrap();
            for folder in 0..20 {
                for file in 0..50 {
                    write(&source.join(format!("d{folder:02}/f{file:02}.txt")), "x");
                }
            }
            let (from, to) = (source.clone(), target.join("project"));
            let writer = std::thread::spawn(move || {
                // Every file has arrived when the last folder is full.
                let full = |folder: usize| {
                    fs::read_dir(to.join(format!("d{folder:02}")))
                        .is_ok_and(|entries| entries.count() == 50)
                };
                while !(0..20).all(full) {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                std::thread::sleep(std::time::Duration::from_micros(250 * step));
                let name = "d05/thesis.txt";
                fs::write(from.join(name), "an hour of work")
                    .is_ok()
                    .then_some(name)
            });
            let report = run(
                &mut FileOperations::new(),
                &mv(vec![source.clone()], &target),
                Decision::Cancel,
            );
            if let Some(name) = writer.join().unwrap() {
                let (stayed, moved) = (source.join(name), target.join("project").join(name));
                let found = if stayed.exists() { &stayed } else { &moved };
                assert_eq!(read(found), "an hour of work", "saved at step {step}");
                if stayed.exists() {
                    assert!(!report.all_succeeded(), "{:?}", report.lines());
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// 5. Copied folders keep their permissions and dates
// ---------------------------------------------------------------------------

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn set_modified(path: &Path, time: SystemTime) {
    let times = fs::FileTimes::new().set_modified(time);
    fs::File::open(path).unwrap().set_times(times).unwrap();
}

#[test]
fn a_copied_folder_keeps_its_permissions_and_date() {
    isolated("a_copied_folder_keeps_its_permissions_and_date", |dirs| {
        let old = UNIX_EPOCH + Duration::new(1_000_000_000, 123_456_789);
        let private = dirs.near.join("private");
        write(&private.join("keys/id"), "secret");
        write(&private.join("locked/read.txt"), "read only");
        for (folder, bits) in [("keys", 0o700), ("locked", 0o555), ("", 0o750)] {
            set_modified(&private.join(folder), old);
            set_mode(&private.join(folder), bits);
        }
        let check = |copy: &Path, locked: u32| {
            assert_eq!(read(&copy.join("keys/id")), "secret");
            assert_eq!(read(&copy.join("locked/read.txt")), "read only");
            for (folder, bits) in [("keys", 0o700), ("locked", locked), ("", 0o750)] {
                let folder = copy.join(folder);
                assert_eq!(mode(&folder), bits, "{}", folder.display());
                assert_eq!(modified(&folder), old, "{}", folder.display());
            }
        };
        let mut operations = FileOperations::new();

        // On one drive, and its undo.
        fs::create_dir(dirs.near.join("to")).unwrap();
        succeed(
            &mut operations,
            &copy(vec![private.clone()], &dirs.near.join("to")),
        );
        check(&dirs.near.join("to/private"), 0o555);
        undo(&mut operations);
        assert!(names(&dirs.near.join("to")).is_empty());

        // To another drive and back. Nothing can be removed from a read-only
        // folder, so that one is opened first.
        succeed(&mut operations, &copy(vec![private.clone()], &dirs.far));
        check(&dirs.far.join("private"), 0o555);
        set_mode(&dirs.far.join("private/locked"), 0o755);
        fs::create_dir(dirs.near.join("moved")).unwrap();
        succeed(
            &mut operations,
            &mv(vec![dirs.far.join("private")], &dirs.near.join("moved")),
        );
        check(&dirs.near.join("moved/private"), 0o755);
        undo(&mut operations);
        check(&dirs.far.join("private"), 0o755);

        // A delete from the other drive, and its undo.
        let request = Request::Trash {
            paths: vec![dirs.far.join("private")],
            scope: Scope::User,
        };
        succeed(&mut operations, &request);
        undo(&mut operations);
        check(&dirs.far.join("private"), 0o755);
    });
}

/// A read-only folder itself, picked: the copy can be undone.
#[test]
fn a_copied_read_only_folder_is_read_only_and_can_be_undone() {
    isolated(
        "a_copied_read_only_folder_is_read_only_and_can_be_undone",
        |dirs| {
            let locked = dirs.near.join("locked");
            write(&locked.join("read.txt"), "read only");
            set_mode(&locked, 0o555);
            for to in [dirs.near.join("to"), dirs.far.join("to")] {
                fs::create_dir(&to).unwrap();
                let mut operations = FileOperations::new();
                succeed(&mut operations, &copy(vec![locked.clone()], &to));
                assert_eq!(mode(&to.join("locked")), 0o555);
                assert_eq!(read(&to.join("locked/read.txt")), "read only");
                undo(&mut operations);
                assert!(names(&to).is_empty());
            }
        },
    );
}

// ---------------------------------------------------------------------------
// 6. One uncopyable item stops a whole folder copy
// ---------------------------------------------------------------------------

/// A folder of 100 files with a pipe, a socket and an unreadable file made
/// among them.
fn folder_with_uncopyable_items(folder: &Path) {
    fs::create_dir_all(folder.join("sub")).unwrap();
    for n in 0..50 {
        write(&folder.join(format!("a{n:02}.txt")), "x");
    }
    let made = Command::new("mkfifo").arg(folder.join("pipe")).status();
    assert!(made.unwrap().success());
    // The socket's file stays when the listener goes.
    let socket = folder.with_file_name("s");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    fs::rename(socket, folder.join("sub/socket")).unwrap();
    write(&folder.join("sub/secret.txt"), "secret");
    set_mode(&folder.join("sub/secret.txt"), 0o000);
    for n in 0..50 {
        write(&folder.join(format!("sub/b{n:02}.txt")), "x");
    }
}

fn why_failed(report: &Report) -> &str {
    match &report.items[0].outcome {
        ItemOutcome::Failed(why) => why,
        other => panic!("{other:?}"),
    }
}

#[test]
fn one_uncopyable_item_is_left_out_and_named() {
    isolated("one_uncopyable_item_is_left_out_and_named", |dirs| {
        let folder = dirs.near.join("folder");
        folder_with_uncopyable_items(&folder);
        let to = dirs.near.join("to");
        fs::create_dir(&to).unwrap();
        let mut operations = FileOperations::new();
        let report = run(
            &mut operations,
            &copy(vec![folder.clone()], &to),
            Decision::Cancel,
        );
        let why = why_failed(&report);
        for left_out in [
            "folder/pipe is a pipe, which can't be copied",
            "folder/sub/socket is a socket, which can't be copied",
            "folder/sub/secret.txt: you aren't allowed to",
            "everything else was copied",
        ] {
            assert!(why.contains(left_out), "{left_out}: {why}");
        }
        assert_eq!(names(&to.join("folder")).len(), 51, "50 files and sub");
        assert_eq!(names(&to.join("folder/sub")).len(), 50);

        // What arrived can be undone.
        undo(&mut operations);
        assert!(names(&to).is_empty());
        assert_eq!(dirs.trashed(), ["folder"]);

        // A pipe picked by itself: nothing arrives, nothing to undo.
        let report = run(
            &mut operations,
            &copy(vec![folder.join("pipe")], &to),
            Decision::Cancel,
        );
        assert_eq!(why_failed(&report), "it's a pipe, which can't be copied");
        assert!(names(&to).is_empty());
        assert_eq!(operations.undo_len(), 0);
    });
}

#[test]
fn a_move_that_leaves_something_out_removes_no_original() {
    isolated(
        "a_move_that_leaves_something_out_removes_no_original",
        |dirs| {
            let folder = dirs.near.join("folder");
            folder_with_uncopyable_items(&folder);
            let mut operations = FileOperations::new();
            let report = run(
                &mut operations,
                &mv(vec![folder.clone()], &dirs.far),
                Decision::Cancel,
            );
            let why = why_failed(&report);
            assert!(
                why.ends_with("everything else was copied, and the original was kept"),
                "{why}"
            );
            assert_eq!(names(&folder).len(), 52, "50 files, pipe and sub");
            assert_eq!(names(&folder.join("sub")).len(), 52);
            assert_eq!(names(&dirs.far.join("folder/sub")).len(), 50);

            // Undo trashes the copy and leaves the original.
            undo(&mut operations);
            assert!(names(&dirs.far).is_empty());
            assert_eq!(names(&folder).len(), 52);
        },
    );
}

#[test]
fn a_delete_that_leaves_something_out_deletes_nothing() {
    isolated(
        "a_delete_that_leaves_something_out_deletes_nothing",
        |dirs| {
            let folder = dirs.far.join("folder");
            folder_with_uncopyable_items(&folder);
            let request = Request::Trash {
                paths: vec![folder.clone()],
                scope: Scope::User,
            };
            let mut operations = FileOperations::new();
            let report = run(&mut operations, &request, Decision::Cancel);
            let why = why_failed(&report);
            assert!(why.contains("left where it was"), "{why}");
            assert!(why.contains("folder/pipe is a pipe"), "{why}");
            assert!(!why.contains("else was copied"), "{why}");
            assert_eq!(names(&folder).len(), 52);
            assert_eq!(names(&folder.join("sub")).len(), 52);
            assert!(dirs.trashed().is_empty());
            let trash = dirs.near.join("home/.local/share/Trash");
            assert!(names(&trash.join("info")).is_empty());
            assert!(names(&trash.join(".gimbal-part")).is_empty());
        },
    );
}

// ---------------------------------------------------------------------------
// 4. Cancel is ignored during a move between drives
// ---------------------------------------------------------------------------

const MIB: u64 = 1 << 20;

/// Run `request`, with Replace for every question, cancelling once `after`
/// bytes are done. Returns the report and how many bytes were done at the end.
fn cancel_after(operations: &mut FileOperations, request: &Request, after: u64) -> (Report, u64) {
    let plan = operations.plan(request);
    let cancellable = gio::Cancellable::new();
    let mut done = 0;
    let report = operations
        .execute(
            &plan,
            &all(&plan, Decision::Replace),
            &cancellable,
            |progress| {
                done = progress.bytes_done;
                if done > after {
                    cancellable.cancel();
                }
            },
        )
        .unwrap();
    (report, done)
}

#[test]
fn cancel_stops_a_move_between_drives_and_keeps_the_originals() {
    isolated(
        "cancel_stops_a_move_between_drives_and_keeps_the_originals",
        |dirs| {
            for is_move in [true, false] {
                let big = dirs.near.join(format!("big-{is_move}"));
                fs::create_dir(&big).unwrap();
                for n in 0..20 {
                    fs::write(big.join(format!("{n}.bin")), vec![7u8; 16 << 20]).unwrap();
                }
                let request = copy_or_move(is_move, vec![big.clone()], &dirs.far);
                let mut operations = FileOperations::new();
                let (report, done) = cancel_after(&mut operations, &request, 40 * MIB);
                assert!(done < 60 * MIB, "it went on to {} MiB", done / MIB);
                assert!(report.cancelled);
                assert_eq!(report.items[0].outcome, ItemOutcome::Cancelled);
                assert_eq!(names(&big).len(), 20, "every original is there");

                // What arrived stays, whole files only, until an undo.
                let copy = dirs.far.join(big.file_name().unwrap());
                let arrived = names(&copy);
                assert!(!arrived.is_empty() && arrived.len() < 20, "{arrived:?}");
                for name in &arrived {
                    assert_eq!(fs::metadata(copy.join(name)).unwrap().len(), 16 * MIB);
                }
                undo(&mut operations);
                assert!(names(&dirs.far).is_empty());
                assert_eq!(names(&big).len(), 20);
            }
        },
    );
}

/// A cancelled single file says cancelled, not "1 failed", and leaves nothing.
#[test]
fn a_cancelled_last_item_is_cancelled_not_failed() {
    isolated("a_cancelled_last_item_is_cancelled_not_failed", |dirs| {
        let file = dirs.near.join("film.mkv");
        fs::write(&file, vec![7u8; 128 << 20]).unwrap();
        for is_move in [true, false] {
            let request = copy_or_move(is_move, vec![file.clone()], &dirs.far);
            let mut operations = FileOperations::new();
            let (report, _) = cancel_after(&mut operations, &request, 16 * MIB);
            assert!(report.cancelled);
            assert_eq!(report.items[0].outcome, ItemOutcome::Cancelled);
            assert_eq!(fs::metadata(&file).unwrap().len(), 128 * MIB);
            assert!(names(&dirs.far).is_empty());
            assert_eq!(operations.undo_len(), 0);
        }
    });
}

/// Undoing a move between drives can be cancelled the same way.
#[test]
fn a_cancelled_undo_of_a_move_keeps_what_was_moved() {
    isolated("a_cancelled_undo_of_a_move_keeps_what_was_moved", |dirs| {
        let folder = dirs.near.join("folder");
        fs::create_dir(&folder).unwrap();
        for n in 0..8 {
            fs::write(folder.join(format!("{n}.bin")), vec![7u8; 16 << 20]).unwrap();
        }
        let mut operations = FileOperations::new();
        succeed(&mut operations, &mv(vec![folder.clone()], &dirs.far));
        let (report, _) = cancel_after(&mut operations, &Request::Undo, 40 * MIB);
        assert!(report.cancelled);
        assert_eq!(report.items[0].outcome, ItemOutcome::Cancelled);
        assert_eq!(names(&dirs.far.join("folder")).len(), 8);

        // The part at the old place goes to the Trash with one more undo.
        assert!(!names(&folder).is_empty());
        undo(&mut operations);
        assert!(!folder.exists());
        assert_eq!(names(&dirs.far.join("folder")).len(), 8);
    });
}

// ---------------------------------------------------------------------------
// 7. Resume forgets Keep Both and Replace
// ---------------------------------------------------------------------------

/// Run `request` with a journal and stop the process, without any cleanup,
/// once `after` bytes are done.
fn run_and_stop(dirs: &Dirs, request: &Request, decision: Decision, after: u64) -> ! {
    let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
    let plan = operations.plan(request);
    let decisions = all(&plan, decision);
    let _ = operations.execute(&plan, &decisions, &gio::Cancellable::new(), |progress| {
        if progress.bytes_done >= after {
            std::process::exit(86);
        }
    });
    panic!("the job finished before it was stopped");
}

/// Resume the one job another process left.
fn resume(dirs: &Dirs) -> Report {
    let jobs = journal::interrupted_jobs(&dirs.jobs());
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
    let journal = jobs[0].path.clone();
    let report = run(
        &mut operations,
        &Request::ResumeJob { journal },
        Decision::Cancel,
    );
    assert!(names(&dirs.jobs()).is_empty(), "the journal went");
    report
}

/// A job stopped during its first item, before one the person had answered
/// Keep Both or Replace for.
#[test]
fn resume_carries_out_the_answers() {
    let test = "resume_carries_out_the_answers";
    isolated(test, |dirs| {
        for (is_move, decision) in [
            (true, Decision::KeepBoth),
            (true, Decision::Replace),
            (false, Decision::KeepBoth),
            (false, Decision::Replace),
        ] {
            let role = format!("{is_move}-{decision:?}");
            let (from, to) = (dirs.near.join(&role), dirs.far.join(&role));
            let request = copy_or_move(
                is_move,
                vec![from.join("big.bin"), from.join("Photos")],
                &to,
            );
            if let Some(mine) = &dirs.role {
                if *mine == role {
                    run_and_stop(dirs, &request, decision, 16 * MIB);
                }
                continue;
            }
            fs::create_dir(&from).unwrap();
            fs::write(from.join("big.bin"), vec![7u8; 64 << 20]).unwrap();
            write(&from.join("Photos/new.jpg"), "new");
            write(&to.join("Photos/old.jpg"), "old");
            let stopped = dirs.another_process(test, &role);
            assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");

            let report = resume(dirs);
            assert!(report.all_succeeded(), "{:?}", report.lines());
            assert_eq!(fs::metadata(to.join("big.bin")).unwrap().len(), 64 * MIB);
            if decision == Decision::KeepBoth {
                assert_eq!(names(&to), ["Photos", "Photos (copy)", "big.bin"]);
                assert_eq!(names(&to.join("Photos")), ["old.jpg"]);
                assert_eq!(names(&to.join("Photos (copy)")), ["new.jpg"]);
            } else {
                assert_eq!(names(&to), ["Photos", "big.bin"]);
                assert_eq!(names(&to.join("Photos")), ["new.jpg"]);
                let trashed = dirs.near.join("home/.local/share/Trash/files");
                assert!(
                    names(&trashed)
                        .iter()
                        .any(|name| name.starts_with("Photos"))
                );
                assert!(names(&trashed.join("Photos")).contains(&"old.jpg".to_string()));
            }
            assert_eq!(from.join("Photos").exists(), !is_move);
        }
    });
}

/// A journal from before the answers were recorded: nobody knows what was
/// asked for, so nothing is merged or replaced.
#[test]
fn resume_leaves_a_target_alone_when_the_answer_isnt_known() {
    isolated(
        "resume_leaves_a_target_alone_when_the_answer_isnt_known",
        |dirs| {
            for kind in [JobKind::Copy, JobKind::Move] {
                let from = dirs.near.join(kind.noun());
                let to = dirs.far.join(kind.noun());
                write(&from.join("Photos/new.jpg"), "new");
                write(&to.join("Photos/old.jpg"), "old");
                let item = JobItem::new(from.join("Photos"), Some(to.join("Photos")));
                let mut record = JobRecord::new(kind, Some(to.clone()), vec![item]);
                record.id = "1-pstopped-0".to_string();
                fs::create_dir_all(dirs.jobs()).unwrap();
                fs::write(dirs.jobs().join("1-pstopped-0.toml"), record.to_toml()).unwrap();

                let report = resume(dirs);
                match &report.items[0].outcome {
                    ItemOutcome::Refused(why) => assert!(why.contains("already there"), "{why}"),
                    other => panic!("{other:?}"),
                }
                assert_eq!(names(&to.join("Photos")), ["old.jpg"]);
                assert_eq!(names(&from.join("Photos")), ["new.jpg"]);
            }
        },
    );
}

// ---------------------------------------------------------------------------
// 8. Folders opened through a link refuse everything
// ---------------------------------------------------------------------------

#[test]
fn everything_works_in_a_folder_opened_through_a_link() {
    isolated(
        "everything_works_in_a_folder_opened_through_a_link",
        |dirs| {
            let (real, link) = (dirs.near.join("real"), dirs.near.join("link"));
            fs::create_dir(&real).unwrap();
            symlink(&real, &link).unwrap();
            for name in ["copied.txt", "moved.txt"] {
                write(&dirs.near.join(name), name);
            }
            let mut operations = FileOperations::new();
            for request in [
                copy(vec![dirs.near.join("copied.txt")], &link),
                mv(vec![dirs.near.join("moved.txt")], &link),
                Request::NewFolder {
                    name: "New Folder".into(),
                    in_folder: link.clone(),
                    scope: Scope::User,
                },
                Request::NewFile {
                    name: "new.txt".into(),
                    in_folder: link.clone(),
                    scope: Scope::User,
                },
                Request::Compress {
                    paths: vec![link.join("copied.txt")],
                    name: "packed.zip".into(),
                    kind: fm_core::archive::ArchiveKind::Zip,
                    scope: Scope::User,
                },
            ] {
                succeed(&mut operations, &request);
            }
            fs::remove_file(real.join("copied.txt")).unwrap();
            let extract = Request::Extract {
                archive: real.join("packed.zip"),
                entries: Vec::new(),
                to: link.clone(),
                wrap: None,
                scope: Scope::User,
            };
            succeed(&mut operations, &extract);
            assert_eq!(
                names(&real),
                [
                    "New Folder",
                    "copied.txt",
                    "moved.txt",
                    "new.txt",
                    "packed.zip"
                ]
            );
            assert_eq!(read(&real.join("copied.txt")), "copied.txt");

            // An item that is a link is copied and moved as a link.
            symlink(&real, dirs.near.join("item")).unwrap();
            fs::create_dir(dirs.near.join("to")).unwrap();
            succeed(
                &mut operations,
                &copy(vec![dirs.near.join("item")], &dirs.near.join("to")),
            );
            assert_eq!(fs::read_link(dirs.near.join("to/item")).unwrap(), real);

            // A link that leads nowhere, or to a file, is still no folder.
            symlink("nowhere", dirs.near.join("dangling")).unwrap();
            symlink(real.join("new.txt"), dirs.near.join("to-a-file")).unwrap();
            for name in ["dangling", "to-a-file"] {
                let plan =
                    operations.plan(&copy(vec![real.join("new.txt")], &dirs.near.join(name)));
                assert_eq!(plan.steps()[0].conflict, Some(Conflict::MissingDestination));
            }
        },
    );
}

// ---------------------------------------------------------------------------
// 10. Names that aren't UTF-8
// ---------------------------------------------------------------------------

#[test]
fn files_with_any_name_can_be_copied_moved_renamed_and_deleted() {
    use std::os::unix::ffi::OsStrExt;
    isolated(
        "files_with_any_name_can_be_copied_moved_renamed_and_deleted",
        |dirs| {
            let odd = std::ffi::OsStr::from_bytes(b"Caf\x82.txt");
            let (here, there) = (dirs.near.join("here"), dirs.near.join("there"));
            fs::create_dir_all(&there).unwrap();
            fs::create_dir_all(&here).unwrap();
            fs::write(here.join(odd), "text").unwrap();
            let mut operations = FileOperations::new();
            succeed(&mut operations, &copy(vec![here.join(odd)], &there));
            succeed(&mut operations, &mv(vec![there.join(odd)], &dirs.far));
            assert_eq!(read(&dirs.far.join(odd)), "text");
            let rename = Request::Rename {
                path: here.join(odd),
                name: "Caf\u{e9}.txt".into(),
                scope: Scope::User,
            };
            succeed(&mut operations, &rename);
            assert_eq!(names(&here), ["Caf\u{e9}.txt"]);
            undo(&mut operations);
            assert_eq!(read(&here.join(odd)), "text");
            let trash = Request::Trash {
                paths: vec![here.join(odd), dirs.far.join(odd)],
                scope: Scope::User,
            };
            succeed(&mut operations, &trash);
            assert_eq!(dirs.trashed().len(), 2);
            undo(&mut operations);
            assert_eq!(read(&here.join(odd)), "text");
            assert_eq!(read(&dirs.far.join(odd)), "text");
        },
    );
}

// ---------------------------------------------------------------------------
// 11. Files picked one by one are slow
// ---------------------------------------------------------------------------

const MANY: usize = 600;

fn text_of(n: usize) -> String {
    format!("contents of file {n:04}")
}

fn make_many(folder: &Path) -> Vec<PathBuf> {
    fs::create_dir_all(folder).unwrap();
    (0..MANY)
        .map(|n| {
            let path = folder.join(format!("f{n:04}.txt"));
            fs::write(&path, text_of(n)).unwrap();
            path
        })
        .collect()
}

/// The four jobs that copy between drives or on one, by name.
fn many_request(job: &str, files: Vec<PathBuf>, to: &Path) -> Request {
    match job {
        "copy" => copy(files, to),
        "move" => mv(files, to),
        _ => Request::Trash {
            paths: files,
            scope: Scope::User,
        },
    }
}

/// With a journal, as the window runs them. Before, each file took 20 to 27 ms
/// (over 12 seconds here); the bound leaves room for a busy computer.
#[test]
fn many_files_picked_one_by_one_are_quick() {
    isolated("many_files_picked_one_by_one_are_quick", |dirs| {
        for (job, on_one_drive) in [
            ("copy", true),
            ("move", true),
            ("trash", true),
            ("copy", false),
            ("move", false),
            ("trash", false),
        ] {
            let drive = if on_one_drive { &dirs.near } else { &dirs.far };
            let files = make_many(&drive.join(format!("from-{job}")));
            let to = dirs.near.join(format!("to-{job}-{on_one_drive}"));
            fs::create_dir(&to).unwrap();
            let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
            let started = std::time::Instant::now();
            succeed(&mut operations, &many_request(job, files.clone(), &to));
            let took = started.elapsed();
            assert!(
                took < Duration::from_secs(4),
                "{job} on one drive {on_one_drive}: {took:?}"
            );
            if job != "trash" {
                assert_eq!(names(&to).len(), MANY);
            }
            assert_eq!(files[0].exists(), job == "copy");
            assert!(names(&dirs.jobs()).is_empty());
            // Every one of them can be undone.
            undo(&mut operations);
            assert!(files.iter().all(|file| file.exists()));
            assert!(names(&to).is_empty());
        }
    });
}

/// Killed at any moment among many small items, nothing is lost, no original
/// goes before the journal says so, and a resume finishes the job.
#[test]
fn a_job_of_many_small_items_killed_part_way_is_finished_by_a_resume() {
    let test = "a_job_of_many_small_items_killed_part_way_is_finished_by_a_resume";
    isolated(test, |dirs| {
        // When to kill: while the copies are being made, or once the first
        // original has gone.
        for (job, removing) in [
            ("copy", false),
            ("move", false),
            ("move", true),
            ("trash", false),
            ("trash", true),
        ] {
            let role = format!("{job}-{removing}");
            let (from, to) = (dirs.far.join(&role), dirs.near.join(&role));
            let files: Vec<PathBuf> = (0..MANY)
                .map(|n| from.join(format!("f{n:04}.txt")))
                .collect();
            if let Some(mine) = &dirs.role {
                if *mine == role {
                    let request = many_request(job, files, &to);
                    succeed(
                        &mut FileOperations::new().with_journal_dir(dirs.jobs()),
                        &request,
                    );
                }
                continue;
            }
            make_many(&from);
            fs::create_dir(&to).unwrap();
            let trash = dirs.near.join("home/.local/share/Trash");
            let written = match job {
                "trash" => trash.join(".gimbal-part"),
                _ => to.clone(),
            };
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(ROLE, &role)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let count = |folder: &Path| fs::read_dir(folder).map_or(0, |entries| entries.count());
            let begun = std::time::Instant::now();
            while match removing {
                true => count(&from) == MANY,
                false => count(&written) < 100,
            } {
                assert!(
                    begun.elapsed() < Duration::from_secs(20),
                    "{role} never began"
                );
                std::hint::spin_loop();
            }
            child.kill().unwrap();
            child.wait().unwrap();

            // Every file is whole somewhere.
            let arrived = match job {
                "trash" => trash.join("files"),
                _ => to.clone(),
            };
            for (n, file) in files.iter().enumerate() {
                let copy = arrived.join(file.file_name().unwrap());
                let place = if file.exists() { file } else { &copy };
                assert_eq!(read(place), text_of(n), "{role}");
            }
            let left = count(&from);
            if job == "copy" {
                assert_eq!(left, MANY);
            }
            let jobs = journal::interrupted_jobs(&dirs.jobs());
            if jobs.is_empty() {
                // The job was quicker than the kill.
                assert!(job == "copy" || left == 0, "{role}: {left} left");
                continue;
            }
            if left < MANY {
                // What the disk said before the first one went.
                for (item, file) in jobs[0].record.items.iter().zip(&files) {
                    let recorded = matches!(
                        item.state,
                        journal::ItemState::Removing | journal::ItemState::Done
                    );
                    assert!(file.exists() || recorded, "{role}: {:?}", item.state);
                }
            }

            let report = resume(dirs);
            assert!(report.all_succeeded(), "{role}: {:?}", report.lines());
            assert_eq!(count(&from), if job == "copy" { MANY } else { 0 });
            for (n, file) in files.iter().enumerate() {
                let copy = arrived.join(file.file_name().unwrap());
                assert_eq!(read(&copy), text_of(n), "{role}");
            }
            assert_eq!(count(&trash.join(".gimbal-part")), 0);
            assert_eq!(count(&arrived), MANY, "{role}: hidden files");
            assert_eq!(count(&trash.join("info")), count(&trash.join("files")));
            // The next job starts with an empty Trash.
            let _ = fs::remove_dir_all(&trash);
        }
    });
}

/// Cancel among many small items: each file is either moved or untouched, and
/// no name in the Trash stays reserved.
#[test]
fn a_cancel_among_many_items_leaves_each_moved_or_untouched() {
    isolated(
        "a_cancel_among_many_items_leaves_each_moved_or_untouched",
        |dirs| {
            for job in ["move", "trash"] {
                let files = make_many(&dirs.far.join(job));
                let to = dirs.near.join(job);
                fs::create_dir(&to).unwrap();
                let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
                let request = many_request(job, files.clone(), &to);
                let (report, _) = cancel_after(&mut operations, &request, 100 * 24);
                assert!(report.cancelled);
                let done = report
                    .items
                    .iter()
                    .filter(|item| item.outcome == ItemOutcome::Done)
                    .count();
                assert!((50..MANY).contains(&done), "{job}: {done}");
                assert_eq!(files.iter().filter(|file| !file.exists()).count(), done);
                let trash = dirs.near.join("home/.local/share/Trash");
                let arrived = if job == "trash" {
                    trash.join("files")
                } else {
                    to
                };
                assert_eq!(names(&arrived).len(), done);
                assert_eq!(
                    names(&trash.join("info")).len(),
                    names(&trash.join("files")).len()
                );
                undo(&mut operations);
                assert!(files.iter().all(|file| file.exists()));
            }
        },
    );
}

// ---------------------------------------------------------------------------
// 12. Copies on btrfs aren't instant, and sparse files fill up
// ---------------------------------------------------------------------------

/// The bytes `path` doesn't share with another file, from btrfs itself; `None`
/// on another filesystem or without its tools.
fn exclusive_bytes(path: &Path) -> Option<u64> {
    let output = Command::new("btrfs")
        .args(["filesystem", "du", "--raw"])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let line = text.lines().nth(1)?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[test]
fn a_copy_on_one_btrfs_drive_shares_its_data() {
    isolated("a_copy_on_one_btrfs_drive_shares_its_data", |dirs| {
        let big = dirs.near.join("big.bin");
        // Contents btrfs can't compress away.
        let mut state = 1u64;
        let noise: Vec<u8> = (0..(100u64 << 20) / 8)
            .flat_map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            })
            .collect();
        fs::write(&big, &noise).unwrap();
        fs::File::open(&big).unwrap().sync_all().unwrap();
        fs::create_dir(dirs.near.join("to")).unwrap();
        succeed(
            &mut FileOperations::new(),
            &copy(vec![big.clone()], &dirs.near.join("to")),
        );
        let copied = dirs.near.join("to/big.bin");
        assert!(fs::read(&copied).unwrap() == noise);
        match exclusive_bytes(&copied) {
            Some(exclusive) => assert_eq!(exclusive, 0, "bytes of its own"),
            None => eprintln!("skipped: /tmp isn't btrfs, or its tools aren't here"),
        }
        // To another drive it is a copy, byte for byte.
        succeed(&mut FileOperations::new(), &copy(vec![big], &dirs.far));
        assert!(fs::read(dirs.far.join("big.bin")).unwrap() == noise);
    });
}

#[test]
fn a_sparse_file_stays_sparse_on_the_same_and_another_drive() {
    isolated(
        "a_sparse_file_stays_sparse_on_the_same_and_another_drive",
        |dirs| {
            for (from, to) in [
                (&dirs.near, dirs.near.join("to")),
                (&dirs.near, dirs.far.clone()),
                (&dirs.far, dirs.near.join("back")),
            ] {
                fs::create_dir_all(&to).unwrap();
                let image = from.join("vm.img");
                let file = fs::File::create(&image).unwrap();
                file.set_len(3 << 30).unwrap();
                std::os::unix::fs::FileExt::write_all_at(&file, b"boot", 1 << 30).unwrap();
                drop(file);
                succeed(&mut FileOperations::new(), &copy(vec![image], &to));
                let copied = fs::metadata(to.join("vm.img")).unwrap();
                assert_eq!(copied.len(), 3 << 30);
                assert!(copied.blocks() * 512 < 2 * MIB, "{}", copied.blocks());
                let mut boot = [0; 4];
                let file = fs::File::open(to.join("vm.img")).unwrap();
                std::os::unix::fs::FileExt::read_exact_at(&file, &mut boot, 1 << 30).unwrap();
                assert_eq!(&boot, b"boot");
                fs::remove_file(to.join("vm.img")).unwrap();
            }
        },
    );
}

// ---------------------------------------------------------------------------
// 13. A folder copied into itself through a link
// ---------------------------------------------------------------------------

#[test]
fn a_folder_never_goes_into_itself_through_a_link() {
    isolated("a_folder_never_goes_into_itself_through_a_link", |dirs| {
        let (real, link) = (dirs.near.join("real"), dirs.near.join("link"));
        write(&real.join("sub/f.txt"), "x");
        symlink(&real, &link).unwrap();
        symlink(real.join("sub"), dirs.near.join("deep")).unwrap();
        for is_move in [false, true] {
            for to in [&link, &link.join("sub"), &dirs.near.join("deep")] {
                let request = copy_or_move(is_move, vec![real.clone()], to);
                let report = run(&mut FileOperations::new(), &request, Decision::Cancel);
                match &report.items[0].outcome {
                    ItemOutcome::Refused(why) => assert!(why.contains("inside itself"), "{why}"),
                    other => panic!("{}: {other:?}", to.display()),
                }
            }
        }
        assert_eq!(names(&real), ["sub"]);
        assert_eq!(names(&real.join("sub")), ["f.txt"]);
        // The link itself may go there, and so may a neighbour.
        write(&dirs.near.join("real2/f.txt"), "x");
        for source in [link.clone(), dirs.near.join("real2")] {
            succeed(&mut FileOperations::new(), &copy(vec![source], &link));
        }
        assert_eq!(names(&real), ["link", "real2", "sub"]);
    });
}

// ---------------------------------------------------------------------------
// 19. Odd copy names
// ---------------------------------------------------------------------------

#[test]
fn duplicates_get_sensible_names() {
    isolated("duplicates_get_sensible_names", |dirs| {
        let here = dirs.near.join("here");
        let long = format!("{}.txt", "n".repeat(250));
        write(&here.join("Project v1.2/a.txt"), "a");
        write(&here.join("a.tar.gz"), "tar");
        write(&here.join(&long), "long");
        let mut operations = FileOperations::new();
        for _ in 0..2 {
            let sources = ["Project v1.2", "a.tar.gz", &long].map(|name| here.join(name));
            succeed(&mut operations, &copy(sources.to_vec(), &here));
        }
        let found = names(&here);
        for name in [
            "Project v1.2 (copy)",
            "Project v1.2 (copy 2)",
            "a (copy).tar.gz",
            "a (copy 2).tar.gz",
            &format!("{} (copy).txt", "n".repeat(244)),
            &format!("{} (copy 2).txt", "n".repeat(242)),
        ] {
            assert!(found.contains(&name.to_string()), "{name}: {found:?}");
        }
        assert_eq!(found.len(), 9);

        // Keep Both names a folder and a file the same way.
        let there = dirs.near.join("there");
        write(&there.join("Project v1.2/b.txt"), "b");
        write(&there.join("a.tar.gz"), "other");
        let sources = vec![here.join("Project v1.2"), here.join("a.tar.gz")];
        run(&mut operations, &copy(sources, &there), Decision::KeepBoth);
        assert_eq!(
            names(&there),
            [
                "Project v1.2",
                "Project v1.2 (copy)",
                "a (copy).tar.gz",
                "a.tar.gz"
            ]
        );
    });
}

/// Stop and Close says the job can be resumed next time, so it can, for each
/// kind of job.
#[test]
fn a_job_stopped_by_closing_the_window_is_resumed_next_time() {
    let test = "a_job_stopped_by_closing_the_window_is_resumed_next_time";
    isolated(test, |dirs| {
        for job in ["copy", "move", "trash"] {
            let (from, to) = (dirs.far.join(job), dirs.near.join(job));
            let sources: Vec<PathBuf> = ["one", "two"].map(|name| from.join(name)).to_vec();
            let trash = dirs.near.join("home/.local/share/Trash");
            let stop = format!("stop-{job}");
            match dirs.role.as_deref() {
                None => {}
                Some(role) if role == stop => {
                    journal::keep_stopped_jobs();
                    let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
                    let request = many_request(job, sources, &to);
                    let (report, _) = cancel_after(&mut operations, &request, 40 * MIB);
                    assert!(report.cancelled);
                    return;
                }
                Some(_) => continue,
            }
            for source in &sources {
                fs::create_dir_all(source).unwrap();
                for n in 0..4 {
                    fs::write(source.join(format!("{n}.bin")), vec![n; 16 << 20]).unwrap();
                }
            }
            fs::create_dir(&to).unwrap();
            let stopped = dirs.another_process(test, &stop);
            assert!(stopped.status.success(), "{stopped:?}");
            assert!(sources.iter().all(|source| names(source).len() == 4));
            let begun = usize::from(job == "trash");
            assert_eq!(names(&trash.join("info")).len(), begun, "{job}");

            let report = resume(dirs);
            assert!(report.all_succeeded(), "{job}: {:?}", report.lines());
            let arrived = if job == "trash" {
                trash.join("files")
            } else {
                to
            };
            assert_eq!(names(&arrived), ["one", "two"]);
            for name in ["one", "two"] {
                for n in 0..4 {
                    let copy = fs::read(arrived.join(name).join(format!("{n}.bin"))).unwrap();
                    assert!(copy == vec![n; 16 << 20], "{job}: {name}/{n}");
                }
            }
            assert_eq!(sources[0].exists(), job == "copy");
        }
    });
}

// ---------------------------------------------------------------------------
// Round 1 of the check (`REVIEW-DEC24-fixes-r1.md`)
// ---------------------------------------------------------------------------

/// Every file and folder under `folder`, folders with a `/`.
fn everything_in(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for name in names(folder) {
        let path = folder.join(&name);
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            found.push(format!("{name}/"));
            found.extend(
                everything_in(&path)
                    .iter()
                    .map(|inside| format!("{name}/{inside}")),
            );
        } else {
            found.push(name);
        }
    }
    found
}

/// The record of a job that was killed with all of `sources` recorded as being
/// copied to `to`.
fn killed_job(dirs: &Dirs, kind: JobKind, sources: &[PathBuf], to: &Path) -> PathBuf {
    let items = sources
        .iter()
        .map(|source| {
            let target = to.join(source.file_name().unwrap());
            let mut item = JobItem::new(source.clone(), Some(target));
            item.state = ItemState::Copying;
            item
        })
        .collect();
    let mut record = JobRecord::new(kind, Some(to.to_path_buf()), items);
    record.id = "1-1-0".into();
    fs::create_dir_all(dirs.jobs()).unwrap();
    let journal = dirs.jobs().join("1-1-0.toml");
    fs::write(&journal, record.to_toml()).unwrap();
    journal
}

/// r1, 1: a whole copy that was waiting for its group is still recorded as
/// being copied. Git doesn't open a repository without its empty folders.
#[test]
fn clean_up_leaves_a_finished_copy_as_it_is() {
    isolated("clean_up_leaves_a_finished_copy_as_it_is", |dirs| {
        for kind in [JobKind::Copy, JobKind::Move] {
            let (from, to) = (dirs.far.join("from"), dirs.near.join("to"));
            for folder in [&from, &to] {
                let _ = fs::remove_dir_all(folder);
                for empty in [".git/refs/heads", ".git/refs/tags", "logs"] {
                    fs::create_dir_all(folder.join("whole").join(empty)).unwrap();
                }
                write(&folder.join("whole/.git/HEAD"), "ref: refs/heads/main\n");
                // Not one of Gimbal's: the original has it too.
                write(&folder.join("whole/.mine.gimbal-part"), "mine");
                fs::create_dir_all(folder.join("begun/empty")).unwrap();
                write(&folder.join("begun/arrived.txt"), "arrived");
                fs::create_dir_all(folder.join("begun/next/inner")).unwrap();
            }
            write(&from.join("begun/next/inner/file.txt"), "not yet");
            write(&from.join("begun/big.bin"), "big");
            write(&to.join("begun/.big.bin.gimbal-part"), "b");
            write(&from.join("later.txt"), "later");
            let sources = ["whole", "begun", "later.txt"].map(|name| from.join(name));
            let before = everything_in(&from);
            let journal = killed_job(dirs, kind, &sources, &to);

            succeed(
                &mut FileOperations::new().with_journal_dir(dirs.jobs()),
                &Request::CleanUpJob { journal },
            );
            assert_eq!(everything_in(&from), before);
            assert_eq!(
                everything_in(&to.join("whole")),
                everything_in(&from.join("whole"))
            );
            assert_eq!(
                everything_in(&to.join("begun")),
                ["arrived.txt", "empty/"],
                "{kind:?}"
            );
            assert_eq!(names(&to), ["begun", "whole"]);
            assert!(names(&dirs.jobs()).is_empty());
        }
    });
}

/// r1, 1: the item being copied can't be interrupted for the ones that are
/// finished, so they're settled before one that takes a while.
#[test]
fn a_finished_item_never_waits_for_a_big_one() {
    isolated("a_finished_item_never_waits_for_a_big_one", |dirs| {
        for (job, many_files) in [("move", false), ("move", true), ("trash", false)] {
            let from = dirs.far.join(format!("{job}-{many_files}"));
            let to = dirs.near.join(format!("{job}-{many_files}"));
            fs::create_dir(&to).unwrap();
            let (small, big) = (from.join("a.txt"), from.join("b"));
            write(&small, "small");
            if many_files {
                fs::create_dir(&big).unwrap();
                for n in 0..1100 {
                    fs::write(big.join(format!("{n}")), "tiny").unwrap();
                }
            } else {
                fs::write(&big, vec![7; 80 * MIB as usize]).unwrap();
            }
            let request = many_request(job, vec![small.clone(), big], &to);
            let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
            let plan = operations.plan(&request);
            let mut waited = 0;
            let mut looked = 0;
            let report = operations
                .execute(
                    &plan,
                    &Decisions::from_plan(&plan),
                    &gio::Cancellable::new(),
                    |progress| {
                        // Part of the second one has arrived.
                        if progress.bytes_done > 5 && progress.items_done == 1 {
                            looked += 1;
                            waited += usize::from(small.exists());
                        }
                    },
                )
                .unwrap();
            assert!(report.all_succeeded(), "{:?}", report.lines());
            assert!(looked > 1, "{job}: {looked}");
            assert_eq!(waited, 0, "{job}, of {looked}");
        }
    });
}

/// r1, 2: a finished file gets its final name and then loses its hidden one.
/// Stopped between the two, it has both.
#[test]
fn a_resume_removes_the_hidden_name_of_a_finished_file() {
    isolated(
        "a_resume_removes_the_hidden_name_of_a_finished_file",
        |dirs| {
            // The state the stopped job left: a whole copy under both names.
            let both_names = |from: &Path, to: &Path| {
                let hidden = to.with_file_name(format!(
                    ".{}.gimbal-part",
                    to.file_name().unwrap().to_str().unwrap()
                ));
                write(from, "text");
                write(&hidden, "text");
                set_modified(&hidden, modified(from));
                fs::hard_link(&hidden, to).unwrap();
            };
            for kind in [JobKind::Copy, JobKind::Move] {
                let (from, to) = (dirs.far.join("from"), dirs.near.join("to"));
                let _ = fs::remove_dir_all(&to);
                both_names(&from.join("a.txt"), &to.join("a.txt"));
                both_names(&from.join("folder/b.txt"), &to.join("folder/b.txt"));
                // Not one of Gimbal's: the original has it too.
                for name in ["folder/c.txt", "folder/.c.txt.gimbal-part"] {
                    write(&from.join(name), name);
                    write(&to.join(name), name);
                }
                let sources = ["a.txt", "folder"].map(|name| from.join(name));
                killed_job(dirs, kind, &sources, &to);
                let report = resume(dirs);
                assert!(report.all_succeeded(), "{kind:?}: {:?}", report.lines());
                assert_eq!(names(&to), ["a.txt", "folder"], "{kind:?}");
                assert!(!to.join("folder/.b.txt.gimbal-part").exists(), "{kind:?}");
                assert!(to.join("folder/.c.txt.gimbal-part").exists(), "{kind:?}");
            }

            // In the Trash, the same happens in the folder copies are made in.
            let trash = dirs.near.join("home/.local/share/Trash");
            let source = dirs.far.join("deleted.txt");
            fs::create_dir_all(trash.join("files")).unwrap();
            both_names(&source, &trash.join(".gimbal-part/deleted.txt"));
            write(&trash.join("info/deleted.txt.trashinfo"), "[Trash Info]\n");
            let mut item = JobItem::new(source.clone(), Some(trash.join("files/deleted.txt")));
            item.state = ItemState::Copying;
            item.staging = Some(trash.join(".gimbal-part/deleted.txt"));
            item.trash_info = Some(trash.join("info/deleted.txt.trashinfo"));
            let mut record = JobRecord::new(JobKind::Trash, None, vec![item]);
            record.id = "1-1-0".into();
            fs::write(dirs.jobs().join("1-1-0.toml"), record.to_toml()).unwrap();
            let report = resume(dirs);
            assert!(report.all_succeeded(), "{:?}", report.lines());
            assert!(!source.exists());
            assert_eq!(dirs.trashed(), ["deleted.txt"]);
            assert!(names(&trash.join(".gimbal-part")).is_empty());
        },
    );
}

/// r1, 4: Stop and Close in the middle of a big file: what was copied of it
/// stays, and the resume goes on from there. Any other cancel leaves nothing.
#[test]
fn a_file_stopped_by_closing_is_continued_next_time() {
    let test = "a_file_stopped_by_closing_is_continued_next_time";
    isolated(test, |dirs| {
        let trash = dirs.near.join("home/.local/share/Trash");
        let request_of = |job: &str| {
            let sources = ["big.bin", "folder"].map(|name| dirs.far.join(job).join(name));
            many_request(job, sources.to_vec(), &dirs.near.join(job))
        };
        if let Some(role) = dirs.role.as_deref() {
            let (what, job) = role.split_once(' ').unwrap();
            match what {
                "resume" => drop(resume(dirs)),
                _ => {
                    if what == "close" {
                        journal::keep_stopped_jobs();
                    }
                    let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
                    let (report, _) = cancel_after(&mut operations, &request_of(job), 40 * MIB);
                    assert!(report.cancelled);
                }
            }
            return;
        }
        for job in ["copy", "move", "trash"] {
            let (from, to) = (dirs.far.join(job), dirs.near.join(job));
            fs::create_dir_all(from.join("folder")).unwrap();
            fs::write(from.join("big.bin"), vec![7; 64 << 20]).unwrap();
            fs::write(from.join("folder/small.txt"), "small").unwrap();
            fs::create_dir(&to).unwrap();
            let (written, arrived) = match job {
                "trash" => (trash.join(".gimbal-part"), trash.join("files")),
                _ => (to.clone(), to.clone()),
            };
            let stop = |how: &str| {
                let stopped = dirs.another_process(test, &format!("{how} {job}"));
                assert!(stopped.status.success(), "{stopped:?}");
                assert_eq!(names(&from), ["big.bin", "folder"], "{how} {job}");
            };

            stop("cancel");
            assert!(names(&written).is_empty(), "{job}: {:?}", names(&written));
            assert!(names(&trash.join("info")).is_empty(), "{job}");
            assert!(names(&dirs.jobs()).is_empty(), "{job}");

            // Clean Up removes all of it again.
            stop("close");
            assert_eq!(names(&written), [".big.bin.gimbal-part"], "{job}");
            let journal = journal::interrupted_jobs(&dirs.jobs())[0].path.clone();
            let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
            succeed(&mut operations, &Request::CleanUpJob { journal });
            assert!(names(&written).is_empty(), "{job}: {:?}", names(&written));
            assert!(names(&trash.join("info")).is_empty(), "{job}");
            assert!(names(&dirs.jobs()).is_empty(), "{job}");

            stop("close");
            let part = fs::metadata(written.join(".big.bin.gimbal-part")).unwrap();
            assert!(part.len() >= 40 * MIB, "{job}: {}", part.len());
            let resumed = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(ROLE, format!("resume {job}"))
                .env("GIMBAL_LOG", "1")
                .output()
                .unwrap();
            assert!(resumed.status.success(), "{resumed:?}");
            let log = String::from_utf8_lossy(&resumed.stderr);
            let from_there = format!("from {} bytes", part.len());
            assert!(log.contains(&from_there), "{job}: {log}");
            assert_eq!(names(&arrived), ["big.bin", "folder"], "{job}");
            assert!(fs::read(arrived.join("big.bin")).unwrap() == vec![7; 64 << 20]);
            assert_eq!(read(&arrived.join("folder/small.txt")), "small");
            assert_eq!(names(&from).is_empty(), job != "copy");
            assert!(names(&trash.join(".gimbal-part")).is_empty(), "{job}");
        }
    });
}

// ---------------------------------------------------------------------------
// Round 2: an item that replaces another item of its own job
// ---------------------------------------------------------------------------

/// The files and folders in `folder`, and what each file says.
fn contents(folder: &Path) -> Vec<(String, String)> {
    let text = |name: &String| fs::read_to_string(folder.join(name)).unwrap_or_default();
    everything_in(folder)
        .into_iter()
        .map(|name| (name.clone(), text(&name)))
        .collect()
}

/// Items with one name from three folders, all answered Replace: each is done,
/// and an undo puts each back where it was.
#[test]
fn items_that_replace_each_other_can_be_undone() {
    isolated("items_that_replace_each_other_can_be_undone", |dirs| {
        let drives = [
            (&dirs.near, &dirs.near),
            (&dirs.near, &dirs.far),
            (&dirs.far, &dirs.near),
        ];
        for is_move in [true, false] {
            for (n, (from, to)) in drives.into_iter().enumerate() {
                let from = from.join(format!("from-{is_move}-{n}"));
                let to = to.join(format!("to-{is_move}-{n}"));
                let mut items = Vec::new();
                // Of three sizes, so that none passes for a copy of another.
                for (place, text) in [("one", "1"), ("two", "22"), ("three", "333")] {
                    write(&from.join(place).join("a.txt"), text);
                    write(&from.join(place).join("folder").join(place), text);
                    items.extend(["a.txt", "folder"].map(|name| from.join(place).join(name)));
                }
                write(&to.join("a.txt"), "there before");
                let before = [&from, &to].map(|folder| contents(folder));

                let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
                let request = copy_or_move(is_move, items.clone(), &to);
                // Only `a.txt` is there already.
                let conflicts: Vec<_> = operations
                    .plan(&request)
                    .steps()
                    .iter()
                    .map(|step| step.conflict)
                    .collect();
                let (there, another) = (Conflict::TargetExists, Conflict::AnotherItem);
                assert_eq!(conflicts[..2], [Some(there), None]);
                assert_eq!(conflicts[2..4], [Some(there), Some(another)]);
                assert_eq!(conflicts[4..], [Some(there), Some(another)]);
                let report = run(&mut operations, &request, Decision::Replace);
                assert!(report.all_succeeded(), "{to:?}: {:?}", report.lines());
                assert_eq!(everything_in(&to), ["a.txt", "folder/", "folder/three"]);
                assert_eq!(read(&to.join("a.txt")), "333");
                assert!(items.iter().all(|item| item.exists() != is_move));

                undo(&mut operations);
                let after = [&from, &to].map(|folder| contents(folder));
                assert_eq!(after, before);
                assert!(!is_move || dirs.trashed().is_empty());
            }
        }
    });
}

/// The second item can't be moved, after the first had made way for it: an
/// undo still puts the first back where it came from.
#[test]
fn an_item_replaced_for_one_that_fails_can_be_undone() {
    isolated(
        "an_item_replaced_for_one_that_fails_can_be_undone",
        |dirs| {
            for to in [dirs.near.join("to"), dirs.far.join("to")] {
                let [one, two] = ["one", "two"].map(|place| dirs.near.join(place).join("a.txt"));
                write(&one, "1");
                write(&two, "22");
                fs::create_dir(&to).unwrap();
                // Neither a rename nor a copy works.
                set_mode(&two, 0);
                set_mode(two.parent().unwrap(), 0o500);
                let mut operations = FileOperations::new();
                let request = mv(vec![one.clone(), two.clone()], &to);
                let report = run(&mut operations, &request, Decision::Replace);
                assert_eq!(report.items[0].outcome, ItemOutcome::Done);
                assert!(matches!(report.items[1].outcome, ItemOutcome::Failed(_)));
                set_mode(two.parent().unwrap(), 0o700);
                set_mode(&two, 0o600);

                undo(&mut operations);
                assert_eq!([read(&one), read(&two)], ["1", "22"]);
                assert!(names(&to).is_empty() && dirs.trashed().is_empty());
            }
        },
    );
}

/// Two files with one name picked in two folders of an archive.
#[test]
fn an_extracted_file_that_replaces_another_can_be_undone() {
    isolated(
        "an_extracted_file_that_replaces_another_can_be_undone",
        |dirs| {
            let photos = dirs.near.join("photos");
            write(&photos.join("one/a.txt"), "1");
            write(&photos.join("two/a.txt"), "22");
            let to = dirs.near.join("to");
            fs::create_dir(&to).unwrap();
            let mut operations = FileOperations::new();
            succeed(
                &mut operations,
                &Request::Compress {
                    paths: vec![photos],
                    name: "photos.zip".into(),
                    kind: fm_core::archive::ArchiveKind::Zip,
                    scope: Scope::User,
                },
            );
            let request = Request::Extract {
                archive: dirs.near.join("photos.zip"),
                entries: vec!["photos/one/a.txt".into(), "photos/two/a.txt".into()],
                to: to.clone(),
                wrap: None,
                scope: Scope::User,
            };
            assert_eq!(
                operations.plan(&request).steps()[1].conflict,
                Some(Conflict::AnotherItem)
            );
            let report = run(&mut operations, &request, Decision::Replace);
            assert!(report.all_succeeded(), "{:?}", report.lines());
            assert_eq!(read(&to.join("a.txt")), "22");
            undo(&mut operations);
            assert!(names(&to).is_empty(), "{:?}", contents(&to));
        },
    );
}

/// A job stopped with the first item copied, and the one that replaces it not
/// begun.
#[test]
fn a_resumed_item_replaces_another_of_its_job() {
    let test = "a_resumed_item_replaces_another_of_its_job";
    isolated(test, |dirs| {
        for is_move in [true, false] {
            let role = is_move.to_string();
            let (from, to) = (dirs.far.join(&role), dirs.near.join(&role));
            let items = ["one", "two"].map(|place| from.join(place).join("a.bin"));
            if let Some(mine) = &dirs.role {
                if *mine == role {
                    let request = copy_or_move(is_move, items.to_vec(), &to);
                    run_and_stop(dirs, &request, Decision::Replace, 16 * MIB);
                }
                continue;
            }
            write(&items[1], "second");
            write(&items[0], "");
            fs::write(&items[0], vec![1; 16 << 20]).unwrap();
            fs::create_dir(&to).unwrap();
            let stopped = dirs.another_process(test, &role);
            assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");
            assert!(items.iter().all(|item| item.exists()), "{role}");

            let report = resume(dirs);
            assert!(report.all_succeeded(), "{role}: {:?}", report.lines());
            assert_eq!(names(&to), ["a.bin"], "{role}");
            assert_eq!(read(&to.join("a.bin")), "second", "{role}");
            assert!(items.iter().all(|item| item.exists() != is_move), "{role}");
        }
    });
}

/// Cancel while a file is on its way between another drive and the Trash, for
/// a Replace or an undo: cancelled, not "1 failed", and it's where it was.
#[test]
fn a_cancel_on_the_way_to_or_from_the_trash_is_a_cancel() {
    isolated(
        "a_cancel_on_the_way_to_or_from_the_trash_is_a_cancel",
        |dirs| {
            let (new, old) = (dirs.near.join("film.mkv"), dirs.far.join("film.mkv"));
            let size = |path: &Path| fs::metadata(path).map(|metadata| metadata.len()).ok();
            let cancel = |operations: &mut FileOperations, request: &Request| {
                let (report, _) = cancel_after(operations, request, 16 * MIB);
                assert!(report.cancelled, "{request:?}: {:?}", report.lines());
                assert_eq!(report.items[0].outcome, ItemOutcome::Cancelled);
            };
            write(&new, "new");
            fs::write(&old, vec![7u8; 64 << 20]).unwrap();
            for is_move in [true, false] {
                let request = copy_or_move(is_move, vec![new.clone()], &dirs.far);
                cancel(&mut FileOperations::new(), &request);
                assert_eq!((size(&new), size(&old)), (Some(3), Some(64 * MIB)));
                assert!(dirs.trashed().is_empty());
            }

            // The undo of a delete, which brings it back to its drive.
            let mut operations = FileOperations::new();
            let paths = vec![old.clone()];
            let scope = Scope::User;
            succeed(&mut operations, &Request::Trash { paths, scope });
            cancel(&mut operations, &Request::Undo);
            assert_eq!((size(&old), dirs.trashed().len()), (None, 1));

            // The undo of a copy, which puts the copy in the Trash.
            fs::write(&new, vec![7u8; 64 << 20]).unwrap();
            succeed(&mut operations, &copy(vec![new.clone()], &dirs.far));
            cancel(&mut operations, &Request::Undo);
            assert_eq!((size(&old), dirs.trashed().len()), (Some(64 * MIB), 1));
        },
    );
}

/// Stop and Close while a Replace is putting the old file in the Trash, and
/// again while the resume does: the next resume still carries out the answer.
#[test]
fn a_replace_stopped_by_closing_is_resumed_next_time() {
    let test = "a_replace_stopped_by_closing_is_resumed_next_time";
    isolated(test, |dirs| {
        let (new, old) = (dirs.near.join("film.mkv"), dirs.far.join("film.mkv"));
        if let Some(role) = &dirs.role {
            let request = match journal::interrupted_jobs(&dirs.jobs()).first() {
                Some(job) => Request::ResumeJob {
                    journal: job.path.clone(),
                },
                None => mv(vec![new], &dirs.far),
            };
            assert_eq!(
                role == "again",
                matches!(request, Request::ResumeJob { .. })
            );
            journal::keep_stopped_jobs();
            let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
            let (report, _) = cancel_after(&mut operations, &request, 16 * MIB);
            assert!(report.cancelled, "{:?}", report.lines());
            return;
        }
        write(&new, "new");
        fs::write(&old, vec![7u8; 64 << 20]).unwrap();
        for role in ["first", "again"] {
            let stopped = dirs.another_process(test, role);
            assert!(stopped.status.success(), "{role}: {stopped:?}");
            assert_eq!(fs::metadata(&old).unwrap().len(), 64 * MIB, "{role}");
            assert!(new.exists() && dirs.trashed().is_empty(), "{role}");
        }
        let report = resume(dirs);
        assert!(report.all_succeeded(), "{:?}", report.lines());
        assert_eq!(read(&old), "new");
        assert!(!new.exists());
        assert_eq!(dirs.trashed(), ["film.mkv"]);
    });
}

// ---------------------------------------------------------------------------
// Round 3: what a Replace takes to the Trash is counted, and a crash then
// leaves nothing behind
// ---------------------------------------------------------------------------

/// Run `request`, with Replace for every question. The last progress it tells
/// about, after checking that it never says more is done than there is.
fn last_progress(operations: &mut FileOperations, request: &Request) -> (u64, Option<u64>) {
    let plan = operations.plan(request);
    let mut last = (0, None);
    let report = operations
        .execute(
            &plan,
            &all(&plan, Decision::Replace),
            &gio::Cancellable::new(),
            |progress| {
                last = (progress.bytes_done, progress.bytes_total);
                assert!(last.1.is_some_and(|total| last.0 <= total), "{last:?}");
            },
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    last
}

/// The old file a Replace takes from another drive to the Trash is counted, and
/// so is an item of the job that a later one replaces.
#[test]
fn the_total_counts_what_a_replace_takes_to_the_trash() {
    isolated(
        "the_total_counts_what_a_replace_takes_to_the_trash",
        |dirs| {
            let big = |path: &Path, mib: usize| {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, vec![7u8; mib << 20]).unwrap();
            };
            for is_move in [false, true] {
                let to = dirs.far.join(is_move.to_string());
                let items = ["one", "two"].map(|place| dirs.near.join(place).join("a.bin"));
                big(&items[0], 1);
                big(&items[1], 2);
                big(&to.join("a.bin"), 9);
                let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
                let request = copy_or_move(is_move, items.to_vec(), &to);
                let (done, total) = last_progress(&mut operations, &request);
                // The two, the old one, and the first of the two.
                assert_eq!((done, total), (13 * MIB, Some(13 * MIB)), "{is_move}");
            }

            // A resumed job counts the same way.
            let (new, old) = (dirs.near.join("film.mkv"), dirs.far.join("film.mkv"));
            big(&new, 1);
            big(&old, 9);
            let journal = killed_job(dirs, JobKind::Copy, &[new], &dirs.far);
            let mut record = JobRecord::parse(&read(&journal)).unwrap();
            record.items[0].state = ItemState::Pending;
            record.items[0].answer = Some(journal::Answer::Replace);
            fs::write(&journal, record.to_toml()).unwrap();
            let mut operations = FileOperations::new().with_journal_dir(dirs.jobs());
            let resumed = last_progress(&mut operations, &Request::ResumeJob { journal });
            assert_eq!(resumed, (10 * MIB, Some(10 * MIB)));
        },
    );
}

/// An item answered Skip isn't part of the total.
#[test]
fn the_total_leaves_out_what_is_skipped() {
    isolated("the_total_leaves_out_what_is_skipped", |dirs| {
        for name in ["a.bin", "b.bin"] {
            fs::write(dirs.near.join(name), vec![7u8; 1 << 20]).unwrap();
        }
        fs::write(dirs.far.join("a.bin"), "there before").unwrap();
        let items = ["a.bin", "b.bin"].map(|name| dirs.near.join(name));
        let mut operations = FileOperations::new();
        let plan = operations.plan(&copy(items.to_vec(), &dirs.far));
        let mut last = (0, None);
        operations
            .execute(
                &plan,
                &all(&plan, Decision::Skip),
                &gio::Cancellable::new(),
                |progress| last = (progress.bytes_done, progress.bytes_total),
            )
            .unwrap();
        assert_eq!(last, (MIB, Some(MIB)));
    });
}

/// Killed while a Replace takes the old file from another drive to the Trash:
/// the next start clears what was copied of it, and the job can be resumed.
#[test]
fn a_replace_killed_on_its_way_to_the_trash_leaves_nothing() {
    let test = "a_replace_killed_on_its_way_to_the_trash_leaves_nothing";
    isolated(test, |dirs| {
        let items = ["first.txt", "film.mkv"].map(|name| dirs.near.join(name));
        let old = dirs.far.join("film.mkv");
        if dirs.role.is_some() {
            let request = mv(items.to_vec(), &dirs.far);
            run_and_stop(dirs, &request, Decision::Replace, 32 * MIB);
        }
        write(&items[0], "first");
        write(&items[1], "new");
        fs::write(&old, vec![7u8; 64 << 20]).unwrap();
        let killed = dirs.another_process(test, "killed");
        assert_eq!(killed.status.code(), Some(86), "{killed:?}");
        let trash = dirs.near.join("home/.local/share/Trash");
        assert_eq!(
            names(&trash.join(".gimbal-part")),
            [".film.mkv.gimbal-part"]
        );
        assert_eq!(names(&trash.join("info")), ["film.mkv.trashinfo"]);

        let operations = FileOperations::new().with_journal_dir(dirs.jobs());
        operations.clear_leftovers();
        assert!(names(&trash.join(".gimbal-part")).is_empty());
        assert!(names(&trash.join("info")).is_empty());
        assert_eq!(fs::metadata(&old).unwrap().len(), 64 * MIB);

        let report = resume(dirs);
        assert!(report.all_succeeded(), "{:?}", report.lines());
        assert_eq!(read(&old), "new");
        assert_eq!(dirs.trashed(), ["film.mkv"]);
        assert_eq!(names(&trash.join("info")), ["film.mkv.trashinfo"]);
    });
}

/// What `clear_leftovers` removes, what it puts in the Trash, and what it
/// leaves alone.
#[test]
fn only_copies_that_are_of_no_use_are_cleared() {
    isolated("only_copies_that_are_of_no_use_are_cleared", |dirs| {
        let trash = dirs.near.join("home/.local/share/Trash");
        let (staging, info) = (trash.join(".gimbal-part"), trash.join("info"));
        let reserve = |name: &str, original: &Path| {
            let text = format!(
                "[Trash Info]\nPath={}\nDeletionDate=2026-12-25T10:00:00\n",
                original.display()
            );
            write(&info.join(format!("{name}.trashinfo")), &text);
        };
        fs::create_dir_all(trash.join("files")).unwrap();
        fs::create_dir_all(dirs.jobs()).unwrap();

        // Of no use: a piece of a file, a copy of what is still there, and what
        // there is of a folder that is still there.
        let original = |name: &str| dirs.far.join(name);
        write(&original("piece.bin"), "the whole file");
        write(&staging.join(".piece.bin.gimbal-part"), "the wh");
        reserve("piece.bin", &original("piece.bin"));
        write(&original("same.txt"), "same");
        write(&staging.join("same.txt.2"), "same");
        set_modified(&staging.join("same.txt.2"), modified(&original("same.txt")));
        reserve("same.txt.2", &original("same.txt"));
        write(&original("folder/a.txt"), "a");
        write(&original("folder/b.txt"), "b");
        write(&staging.join("folder/a.txt"), "a");
        write(&staging.join("folder/.b.txt.gimbal-part"), "");
        reserve("folder", &original("folder"));
        // The only copy left: the original is gone, or another file by now.
        write(&staging.join("gone.txt"), "gone");
        reserve("gone.txt", &original("gone.txt"));
        write(&original("changed.txt"), "something newer");
        write(&staging.join("changed.txt"), "changed");
        reserve("changed.txt", &original("changed.txt"));
        // Not known: its drive isn't there. Or not Gimbal's to clear: a job's
        // record has it, or it's another program's new reservation.
        write(&staging.join("away.txt"), "away");
        reserve("away.txt", Path::new("/no/such/drive/away.txt"));
        write(&original("deleted.txt"), "deleted");
        write(&staging.join("deleted.txt"), "del");
        reserve("deleted.txt", &original("deleted.txt"));
        let mut item = JobItem::new(
            original("deleted.txt"),
            Some(trash.join("files/deleted.txt")),
        );
        item.state = ItemState::Copying;
        item.staging = Some(staging.join("deleted.txt"));
        item.trash_info = Some(info.join("deleted.txt.trashinfo"));
        let mut record = JobRecord::new(JobKind::Trash, None, vec![item]);
        record.id = "1-1-0".into();
        fs::write(dirs.jobs().join("1-1-0.toml"), record.to_toml()).unwrap();
        reserve("theirs.txt", &original("theirs.txt"));
        // A journal write that a killed process never finished, and one that is
        // going on.
        let writing = |pid: u32| format!(".1-1-0.toml.tmp-{pid}-17-1");
        write(&dirs.jobs().join(writing(u32::MAX)), "vers");
        write(&dirs.jobs().join(writing(std::process::id())), "vers");

        // Nothing while another Gimbal Files is copying there.
        let before = everything_in(&trash);
        let operations = FileOperations::new().with_journal_dir(dirs.jobs());
        let other = fs::File::open(&staging).unwrap();
        other.lock_shared().unwrap();
        operations.clear_leftovers();
        assert_eq!(everything_in(&trash), before);
        drop(other);

        operations.clear_leftovers();
        assert_eq!(names(&staging), ["away.txt", "deleted.txt"]);
        assert_eq!(dirs.trashed(), ["changed.txt", "gone.txt"]);
        assert_eq!(read(&trash.join("files/changed.txt")), "changed");
        assert_eq!(
            names(&info),
            [
                "away.txt.trashinfo",
                "changed.txt.trashinfo",
                "deleted.txt.trashinfo",
                "gone.txt.trashinfo",
                "theirs.txt.trashinfo",
            ]
        );
        assert_eq!(
            names(&dirs.jobs()),
            [writing(std::process::id()), "1-1-0.toml".to_string()]
        );
        for (name, text) in [
            ("piece.bin", "the whole file"),
            ("same.txt", "same"),
            ("folder/b.txt", "b"),
            ("changed.txt", "something newer"),
        ] {
            assert_eq!(read(&original(name)), text);
        }

        // A job that copies there holds the folder.
        let mut operations = FileOperations::new();
        let paths = vec![original("same.txt")];
        let scope = Scope::User;
        succeed(&mut operations, &Request::Trash { paths, scope });
        assert!(fs::File::open(&staging).unwrap().try_lock().is_err());
    });
}
