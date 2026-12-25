// SPDX-License-Identifier: GPL-3.0-or-later
//! The Dec 24, 2026 review's problems (`docs/notes/review-dec24.md`), one
//! section each.
//!
//! Every test runs itself again as a child whose `HOME`, `XDG_DATA_HOME` and
//! `XDG_STATE_HOME` are inside a scratch folder under `/tmp/gimbal-*`, so the
//! Trash and the journals it uses are never Kyle's. "The other drive" is
//! `/dev/shm`, another filesystem.

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use fm_core::admin::Scope;
use fm_core::fileops::{
    Conflict, Decision, Decisions, FileOperations, ItemOutcome, Plan, Report, Request,
};

const CHILD: &str = "GIMBAL_REVIEW24_CHILD";

/// A child's scratch folders.
struct Dirs {
    /// On btrfs on Gimbal OS, with the home folder and its Trash.
    near: PathBuf,
    /// The other drive.
    far: PathBuf,
}

impl Dirs {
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
        body(&Dirs { near, far });
        return;
    }
    let tag = format!("gimbal-review24-{}-{test}", std::process::id());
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
