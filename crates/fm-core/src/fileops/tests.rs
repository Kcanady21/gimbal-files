// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for planning, decisions, names, reports and the trash-info
//! parser. Anything that trashes a file lives in `tests/trash.rs`, where a
//! child process points `XDG_DATA_HOME` at a scratch folder.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use glib::translate::IntoGlib;
use zip::write::SimpleFileOptions;
use zip::{AesMode, CompressionMethod, ZipWriter};

use super::*;
use crate::command::{Caller, Invocation, Registry};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let number = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from("/tmp")
            .join(format!("gimbal-p2f-{}-{number}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn key(path: impl Into<PathBuf>) -> ItemKey {
    ItemKey::path(path)
}

fn symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn check(name: &str, arguments: &[(&str, &str)]) -> CheckedCommand {
    let invocation = Invocation::new(
        name,
        arguments
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
    );
    Registry::new().validate(Caller::Ui, &invocation).unwrap()
}

fn run(
    operations: &mut FileOperations,
    request: &Request,
    decisions: &Decisions,
    cancellable: &gio::Cancellable,
) -> Report {
    let plan = operations.plan(request);
    operations
        .execute(&plan, decisions, cancellable, |_| {})
        .unwrap()
}

#[derive(Default)]
struct TestTrashState {
    items: Vec<TrashItem>,
    deleted: Vec<String>,
    fail_restore: Vec<String>,
    fail_delete: Vec<String>,
    cancel_during_delete: bool,
    list_calls: usize,
    /// Each item's own local path, for a restore to another drive (P2bm).
    locals: Vec<(String, PathBuf)>,
}

#[derive(Clone, Default)]
struct TestTrash {
    state: Arc<Mutex<TestTrashState>>,
}

impl TestTrash {
    fn with(items: Vec<TrashItem>) -> Self {
        Self {
            state: Arc::new(Mutex::new(TestTrashState {
                items,
                ..TestTrashState::default()
            })),
        }
    }

    fn add(&self, item: TrashItem) {
        self.state.lock().unwrap().items.push(item);
    }

    fn deleted(&self) -> Vec<String> {
        self.state.lock().unwrap().deleted.clone()
    }

    fn remaining(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .items
            .iter()
            .map(|item| item.uri().as_str().to_string())
            .collect()
    }

    fn list_calls(&self) -> usize {
        self.state.lock().unwrap().list_calls
    }
}

impl TrashBackend for TestTrash {
    fn local_path(&self, item: &TrashIdentity) -> Option<PathBuf> {
        self.state
            .lock()
            .unwrap()
            .locals
            .iter()
            .find(|(uri, _)| uri == item.uri().as_str())
            .map(|(_, path)| path.clone())
    }

    fn list(&self) -> Result<Vec<TrashItem>, TrashError> {
        let mut state = self.state.lock().unwrap();
        state.list_calls += 1;
        Ok(state.items.clone())
    }

    fn query_item(&self, uri: &TrashUri) -> Result<TrashItem, TrashError> {
        self.state
            .lock()
            .unwrap()
            .items
            .iter()
            .find(|candidate| candidate.uri() == uri)
            .cloned()
            .ok_or(TrashError::Missing)
    }

    fn restore(
        &self,
        item: &TrashIdentity,
        target: &Path,
        _cancellable: &gio::Cancellable,
    ) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state
            .fail_restore
            .iter()
            .any(|uri| uri == item.uri().as_str())
        {
            return Err("the test backend refused this restore".to_string());
        }
        let Some(index) = state
            .items
            .iter()
            .position(|candidate| candidate.uri() == item.uri())
        else {
            return Err("missing".to_string());
        };
        let fresh = state.items[index].clone();
        if !item.agrees_with(fresh.identity()) {
            return Err("the item changed in the trash".to_string());
        }
        fs::write(target, format!("restored {}", fresh.display_name()))
            .map_err(|error| error.to_string())?;
        state.items.remove(index);
        Ok(())
    }

    fn delete_checked(
        &self,
        item: &TrashIdentity,
        cancellable: &gio::Cancellable,
    ) -> Result<(), TrashError> {
        self.revalidate_object(item)?;
        let mut state = self.state.lock().unwrap();
        if state.cancel_during_delete {
            cancellable.cancel();
            return Err(TrashError::Cancelled);
        }
        if state
            .fail_delete
            .iter()
            .any(|uri| uri == item.uri().as_str())
        {
            return Err(TrashError::Io(
                "the test backend refused this deletion".to_string(),
            ));
        }
        let Some(index) = state
            .items
            .iter()
            .position(|candidate| candidate.uri() == item.uri())
        else {
            return Err(TrashError::Missing);
        };
        state.items.remove(index);
        state.deleted.push(item.uri().as_str().to_string());
        Ok(())
    }
}

fn fingerprint(generation: &str) -> TrashFingerprint {
    let info = gio::FileInfo::new();
    info.set_attribute_string(gio::FILE_ATTRIBUTE_ID_FILE.as_str(), generation);
    info.set_attribute_string(gio::FILE_ATTRIBUTE_ID_FILESYSTEM.as_str(), "l1");
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_UNIX_DEVICE.as_str(), 1);
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_UNIX_INODE.as_str(), 42);
    info.set_attribute_uint32(
        gio::FILE_ATTRIBUTE_STANDARD_TYPE.as_str(),
        u32::try_from(gio::FileType::Regular.into_glib()).unwrap(),
    );
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_TIME_CHANGED.as_str(), 1_700_000_000);
    info.set_attribute_uint32(gio::FILE_ATTRIBUTE_TIME_CHANGED_USEC.as_str(), 123_456);
    info.set_attribute_uint32("time::changed-nsec", 123_456_789);
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_TIME_MODIFIED.as_str(), 1_700_000_000);
    info.set_attribute_uint32("time::modified-nsec", 123_456_789);
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_STANDARD_SIZE.as_str(), 7);
    info.set_attribute_string(gio::FILE_ATTRIBUTE_ETAG_VALUE.as_str(), generation);
    TrashFingerprint::from_file_info(&info)
}

fn core_fingerprint(generation: &str, changed_nsec: u32) -> TrashFingerprint {
    let info = gio::FileInfo::new();
    info.set_attribute_string(gio::FILE_ATTRIBUTE_ID_FILE.as_str(), generation);
    info.set_attribute_string(gio::FILE_ATTRIBUTE_ID_FILESYSTEM.as_str(), "l1");
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_UNIX_DEVICE.as_str(), 1);
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_UNIX_INODE.as_str(), 42);
    info.set_attribute_uint32(
        gio::FILE_ATTRIBUTE_STANDARD_TYPE.as_str(),
        u32::try_from(gio::FileType::Regular.into_glib()).unwrap(),
    );
    info.set_attribute_uint64(gio::FILE_ATTRIBUTE_TIME_CHANGED.as_str(), 1_700_000_000);
    info.set_attribute_uint32("time::changed-nsec", changed_nsec);
    TrashFingerprint::from_file_info(&info)
}

fn trash_item(uri: &str, original: Option<&Path>, deleted_at: Option<i64>) -> TrashItem {
    trash_item_with_fingerprint(uri, original, deleted_at, Some("generation-1"))
}

fn trash_item_with_fingerprint(
    uri: &str,
    original: Option<&Path>,
    deleted_at: Option<i64>,
    generation: Option<&str>,
) -> TrashItem {
    let uri = TrashUri::parse(uri).unwrap();
    let display = uri.name().to_string_lossy().into_owned();
    TrashItem::new(
        TrashIdentity::new(
            uri,
            original.map(Path::to_path_buf),
            deleted_at,
            generation.map(fingerprint),
        ),
        display,
        false,
        None,
    )
}

fn snapshot(root: &Path) -> Vec<(PathBuf, String)> {
    fn walk(root: &Path, current: &Path, entries: &mut Vec<(PathBuf, String)>) {
        let mut children: Vec<_> = fs::read_dir(current).unwrap().flatten().collect();
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let path = child.path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if metadata.file_type().is_symlink() {
                entries.push((
                    relative,
                    format!("link:{}", fs::read_link(&path).unwrap().display()),
                ));
            } else if metadata.is_dir() {
                entries.push((relative, "dir".to_string()));
                walk(root, &path, entries);
            } else {
                entries.push((relative, fs::read_to_string(&path).unwrap_or_default()));
            }
        }
    }

    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Restore and empty trash
// ---------------------------------------------------------------------------

fn restored_operations(_scratch: &Scratch, items: Vec<TrashItem>) -> (FileOperations, TestTrash) {
    for item in &items {
        if let Some(original) = item.original()
            && let Some(parent) = original.parent()
        {
            fs::create_dir_all(parent).unwrap();
        }
    }
    let backend = TestTrash::with(items);
    (
        FileOperations::with_trash_backend(Box::new(backend.clone())),
        backend,
    )
}

#[test]
fn missing_dates_restore_but_missing_locations_do_not() {
    let scratch = Scratch::new("restore-metadata");
    let original = scratch.join("a.txt");
    let with_date = trash_item("trash:///a.txt", Some(&original), Some(1_700_000_000));
    let without_date = trash_item("trash:///b.txt", Some(&scratch.join("b.txt")), None);
    let no_original = trash_item("trash:///c.txt", None, None);
    let (operations, _) =
        restored_operations(&scratch, vec![with_date, without_date.clone(), no_original]);

    let plan = operations.plan(&Request::Restore {
        items: vec![
            without_date.identity().clone(),
            trash_item("trash:///c.txt", None, None).identity().clone(),
        ],
    });
    assert_eq!(plan.steps().len(), 2);
    assert_eq!(plan.steps()[0].conflict, None);
    assert_eq!(plan.steps()[0].target, Some(scratch.join("b.txt")));
    assert_eq!(plan.steps()[1].conflict, Some(Conflict::MissingOriginal));
    assert_eq!(
        plan.steps()[1]
            .trash
            .as_ref()
            .map(|item| item.uri().as_str()),
        Some("trash:///c.txt")
    );
}

#[test]
fn a_missing_original_parent_is_refused_with_its_own_message() {
    let scratch = Scratch::new("restore-parent");
    let missing = scratch.join("gone").join("a.txt");
    let item = trash_item("trash:///a.txt", Some(&missing), None);
    let mut operations =
        FileOperations::with_trash_backend(Box::new(TestTrash::with(vec![item.clone()])));
    let plan = operations.plan(&Request::Restore {
        items: vec![item.identity().clone()],
    });
    assert_eq!(plan.steps()[0].conflict, Some(Conflict::MissingParent));
    assert_eq!(
        Conflict::MissingParent.text(),
        "Original folder no longer exists"
    );

    let report = operations
        .execute(
            &plan,
            &Decisions::new(Vec::new()),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("Original folder no longer exists".to_string())
    );
}

/// An item deleted in a folder opened through a link has the link in its
/// original path.
#[test]
fn a_restore_goes_back_through_a_linked_folder() {
    let scratch = Scratch::new("restore-linked");
    fs::create_dir(scratch.join("real")).unwrap();
    symlink(&scratch.join("real"), &scratch.join("link"));
    let item = trash_item("trash:///a.txt", Some(&scratch.join("link/a.txt")), None);
    let mut operations =
        FileOperations::with_trash_backend(Box::new(TestTrash::with(vec![item.clone()])));
    let report = run(
        &mut operations,
        &Request::Restore {
            items: vec![item.identity().clone()],
        },
        &Decisions::default(),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert!(scratch.join("real/a.txt").is_file());
}

#[test]
fn restore_conflicts_take_apply_to_all_and_a_cancel_runs_nothing() {
    let scratch = Scratch::new("restore-conflicts");
    let folder_a = scratch.join("a");
    let folder_b = scratch.join("b");
    fs::create_dir_all(&folder_a).unwrap();
    fs::create_dir_all(&folder_b).unwrap();
    let target_a = folder_a.join("one.txt");
    let target_b = folder_b.join("two.txt");
    write(&target_a, "old");
    let a = trash_item("trash:///one.txt", Some(&target_a), None);
    let b = trash_item("trash:///two.txt", Some(&target_b), None);
    let (mut operations, backend) = restored_operations(&scratch, vec![a.clone(), b.clone()]);

    let plan = operations.plan(&Request::Restore {
        items: vec![a.identity().clone(), b.identity().clone()],
    });
    assert_eq!(plan.decisions().count(), 1);
    let mut decisions = Decisions::from_plan(&plan);
    decisions.answer(
        ItemKey::Trash(a.identity().uri().clone()),
        Decision::KeepBoth,
        true,
    );
    let report = operations
        .execute(&plan, &decisions, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&target_a), "old");
    assert_eq!(read(&folder_a.join("one (copy).txt")), "restored one.txt");
    assert_eq!(read(&target_b), "restored two.txt");
    assert!(backend.remaining().is_empty());

    let a2 = trash_item(
        "trash:///three.txt",
        Some(&folder_a.join("three.txt")),
        None,
    );
    write(&folder_a.join("three.txt"), "existing");
    let (mut operations, backend) = restored_operations(&scratch, vec![a2.clone()]);
    let plan = operations.plan(&Request::Restore {
        items: vec![a2.identity().clone()],
    });
    let mut decisions = Decisions::from_plan(&plan);
    decisions.answer(
        ItemKey::Trash(a2.identity().uri().clone()),
        Decision::Cancel,
        false,
    );
    let report = operations
        .execute(&plan, &decisions, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(read(&folder_a.join("three.txt")), "existing");
    assert_eq!(backend.remaining(), vec!["trash:///three.txt"]);
}

#[test]
fn a_confirmed_empty_deletes_only_its_snapshot_and_refuses_changes() {
    let scratch = Scratch::new("empty-snapshot");
    let original = scratch.join("a.txt");
    let first = trash_item("trash:///a.txt", Some(&original), Some(1_700_000_000));
    let second = trash_item(
        "trash:///b.txt",
        Some(&scratch.join("b.txt")),
        Some(1_700_000_100),
    );
    let backend = TestTrash::with(vec![first.clone(), second.clone()]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));

    let plan = operations.plan(&Request::EmptyTrash);
    assert_eq!(plan.steps().len(), 2);
    let confirmation = EmptyConfirmation::for_plan(&plan).expect("an empty plan confirms");

    let late = trash_item("trash:///late.txt", Some(&scratch.join("late.txt")), None);
    backend.add(late);
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(
        backend.deleted(),
        vec!["trash:///a.txt", "trash:///b.txt"],
        "the later item is not in the confirmed snapshot"
    );
    assert_eq!(backend.remaining(), vec!["trash:///late.txt"]);

    // A different object at the same URI with identical display metadata is
    // refused. Original path and date alone are not object identity.
    let changing = trash_item(
        "trash:///change.txt",
        Some(&scratch.join("first.txt")),
        Some(1_700_000_200),
    );
    let backend = TestTrash::with(vec![changing.clone()]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    {
        let mut state = backend.state.lock().unwrap();
        state.items[0] = trash_item_with_fingerprint(
            "trash:///change.txt",
            Some(&scratch.join("first.txt")),
            Some(1_700_000_200),
            Some("generation-2"),
        );
    }
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("the item changed in the trash".to_string())
    );
    assert!(backend.deleted().is_empty());
}

#[test]
fn no_confirmation_means_no_deletion() {
    let scratch = Scratch::new("empty-no-confirmation");
    let item = trash_item("trash:///a.txt", Some(&scratch.join("a.txt")), None);
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let error = operations
        .execute(
            &plan,
            &Decisions::new(Vec::new()),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap_err();
    assert_eq!(error, ExecuteError::ConfirmationRequired);
    assert!(backend.deleted().is_empty());

    let wrong = operations.plan(&Request::EmptyTrash);
    let other = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![scratch.join("a.txt")],
        to: scratch.join("dst"),
        helper: false,
    });
    let token = EmptyConfirmation::for_plan(&wrong).unwrap();
    assert_eq!(
        operations
            .execute_empty(&other, token, &gio::Cancellable::new(), |_| {})
            .unwrap_err(),
        ExecuteError::NotAnEmptyPlan
    );
}

#[test]
fn a_partial_empty_and_a_cancel_report_what_was_deleted() {
    let scratch = Scratch::new("empty-partial");
    let a = trash_item("trash:///a.txt", Some(&scratch.join("a.txt")), None);
    let b = trash_item("trash:///b.txt", Some(&scratch.join("b.txt")), None);
    let c = trash_item("trash:///c.txt", Some(&scratch.join("c.txt")), None);
    let backend = TestTrash::with(vec![a, b.clone(), c]);
    backend
        .state
        .lock()
        .unwrap()
        .fail_delete
        .push("trash:///b.txt".to_string());
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(!report.all_succeeded());
    assert_eq!(backend.deleted(), vec!["trash:///a.txt", "trash:///c.txt"]);
    assert_eq!(backend.remaining(), vec!["trash:///b.txt"]);

    let cancellable = gio::Cancellable::new();
    cancellable.cancel();
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_empty(&plan, confirmation, &cancellable, |_| {})
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(
        backend.deleted(),
        vec!["trash:///a.txt", "trash:///c.txt"],
        "cancel adds no deletion"
    );
    assert_eq!(backend.remaining(), vec!["trash:///b.txt"]);
}

#[test]
fn an_already_gone_item_is_skipped_and_the_rest_continue() {
    let scratch = Scratch::new("empty-already-gone");
    let a = trash_item("trash:///a.txt", Some(&scratch.join("a.txt")), None);
    let b = trash_item("trash:///b.txt", Some(&scratch.join("b.txt")), None);
    let backend = TestTrash::with(vec![a, b]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    backend.state.lock().unwrap().items.remove(0);

    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(report.items[0].outcome, ItemOutcome::Skipped);
    assert_eq!(report.items[1].outcome, ItemOutcome::Done);
    assert_eq!(backend.deleted(), vec!["trash:///b.txt"]);
}

#[test]
fn supported_identity_without_optional_etag_or_metadata_deletes() {
    let _scratch = Scratch::new("empty-no-optional");
    let uri = TrashUri::parse("trash:///a.txt").unwrap();
    let item = TrashItem::new(
        TrashIdentity::new(
            uri,
            None,
            None,
            Some(core_fingerprint("generation-1", 123_456_789)),
        ),
        "a.txt".to_string(),
        false,
        None,
    );
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(backend.deleted(), vec!["trash:///a.txt"]);
}

#[test]
fn a_precise_ctime_change_refuses_the_confirmed_item() {
    let scratch = Scratch::new("empty-ctime-change");
    let uri = TrashUri::parse("trash:///a.txt").unwrap();
    let item = TrashItem::new(
        TrashIdentity::new(
            uri.clone(),
            Some(scratch.join("a.txt")),
            Some(1_700_000_000),
            Some(core_fingerprint("generation-1", 123_456_789)),
        ),
        "a.txt".to_string(),
        false,
        None,
    );
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    backend.state.lock().unwrap().items[0] = TrashItem::new(
        TrashIdentity::new(
            uri,
            Some(scratch.join("a.txt")),
            Some(1_700_000_000),
            Some(core_fingerprint("generation-1", 123_456_790)),
        ),
        "a.txt".to_string(),
        false,
        None,
    );

    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("the item changed in the trash".to_string())
    );
    assert!(backend.deleted().is_empty());
}

#[test]
fn trash_dry_runs_list_without_writing() {
    let scratch = Scratch::new("trash-dry-run");
    let item = trash_item("trash:///a.txt", Some(&scratch.join("a.txt")), None);
    let backend = TestTrash::with(vec![item.clone()]);
    let operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let restore = operations.dry_run(&Request::Restore {
        items: vec![item.identity().clone()],
    });
    assert!(restore.iter().any(|line| line.contains("trash:///a.txt")));
    assert_eq!(backend.remaining(), vec!["trash:///a.txt"]);

    let empty = operations.dry_run(&Request::EmptyTrash);
    assert!(
        empty
            .iter()
            .any(|line| line.contains("delete trash:///a.txt"))
    );
    assert_eq!(backend.deleted(), Vec::<String>::new());
    assert_eq!(backend.remaining(), vec!["trash:///a.txt"]);
}

#[test]
fn selected_delete_plans_only_the_typed_items_and_never_lists_trash() {
    let a = trash_item("trash:///a.txt", None, None);
    let b = trash_item("trash:///b.txt", None, None);
    let backend = TestTrash::with(vec![a.clone(), b.clone()]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));

    let request = Request::DeleteSelected {
        items: vec![a.identity().clone()],
    };
    let plan = operations.plan(&request);
    assert_eq!(plan.steps().len(), 1);
    assert_eq!(
        plan.steps()[0]
            .trash
            .as_ref()
            .map(|item| item.uri().as_str()),
        Some("trash:///a.txt")
    );
    assert_eq!(
        backend.list_calls(),
        0,
        "the selected plan must not scan the whole Trash"
    );

    let dry_run = operations.dry_run(&request);
    assert!(dry_run.iter().any(|line| line.contains("trash:///a.txt")));
    assert!(backend.deleted().is_empty());

    let confirmation = SelectedConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_selected(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(backend.deleted(), vec!["trash:///a.txt"]);
    assert_eq!(backend.remaining(), vec!["trash:///b.txt"]);
}

#[test]
fn selected_delete_skips_missing_and_refuses_changed_items() {
    let a = trash_item("trash:///a.txt", None, None);
    let b = trash_item("trash:///b.txt", None, None);
    let unselected = trash_item("trash:///keep.txt", None, None);
    let backend = TestTrash::with(vec![a.clone(), b.clone(), unselected.clone()]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let request = Request::DeleteSelected {
        items: vec![a.identity().clone(), b.identity().clone()],
    };
    let plan = operations.plan(&request);
    let confirmation = SelectedConfirmation::for_plan(&plan).unwrap();

    backend.state.lock().unwrap().items.remove(1);
    backend.state.lock().unwrap().items[0] =
        trash_item_with_fingerprint("trash:///a.txt", None, None, Some("generation-2"));

    let report = operations
        .execute_selected(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("the item changed in the trash".to_string())
    );
    assert_eq!(report.items[1].outcome, ItemOutcome::Skipped);
    assert!(backend.deleted().is_empty());
    assert_eq!(
        backend.remaining(),
        vec!["trash:///a.txt", "trash:///keep.txt"]
    );
}

#[test]
fn selected_delete_missing_optional_metadata_still_deletes() {
    let item = trash_item_with_fingerprint("trash:///a.txt", None, None, Some("generation-1"));
    let backend = TestTrash::with(vec![item.clone()]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let request = Request::DeleteSelected {
        items: vec![item.identity().clone()],
    };
    let plan = operations.plan(&request);
    assert_eq!(plan.steps()[0].conflict, None);
    let confirmation = SelectedConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_selected(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(backend.deleted(), vec!["trash:///a.txt"]);
}

#[test]
fn selected_delete_refuses_an_unavailable_identity() {
    let item = trash_item_with_fingerprint("trash:///a.txt", None, None, None);
    let backend = TestTrash::with(vec![item.clone()]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let request = Request::DeleteSelected {
        items: vec![item.identity().clone()],
    };
    let plan = operations.plan(&request);
    assert_eq!(plan.steps()[0].conflict, Some(Conflict::Unverified));
    let confirmation = SelectedConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_selected(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("Cannot verify this Trash item is unchanged".to_string())
    );
    assert!(backend.deleted().is_empty());
    assert_eq!(backend.remaining(), vec!["trash:///a.txt"]);
}

#[test]
fn selected_delete_reports_a_mixed_result_and_a_final_cancel() {
    let a = trash_item("trash:///a.txt", None, None);
    let b = trash_item("trash:///b.txt", None, None);
    let c = trash_item("trash:///c.txt", None, None);
    let backend = TestTrash::with(vec![a.clone(), b.clone(), c.clone()]);
    backend
        .state
        .lock()
        .unwrap()
        .fail_delete
        .push("trash:///b.txt".to_string());
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let request = Request::DeleteSelected {
        items: vec![
            a.identity().clone(),
            b.identity().clone(),
            c.identity().clone(),
        ],
    };
    let plan = operations.plan(&request);
    let confirmation = SelectedConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_selected(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(!report.all_succeeded());
    assert_eq!(backend.deleted(), vec!["trash:///a.txt", "trash:///c.txt"]);
    assert_eq!(backend.remaining(), vec!["trash:///b.txt"]);

    let d = trash_item("trash:///d.txt", None, None);
    let backend = TestTrash::with(vec![d.clone()]);
    backend.state.lock().unwrap().cancel_during_delete = true;
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let request = Request::DeleteSelected {
        items: vec![d.identity().clone()],
    };
    let plan = operations.plan(&request);
    let confirmation = SelectedConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_selected(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.items[0].outcome, ItemOutcome::Cancelled);
    assert!(backend.deleted().is_empty());
}

#[test]
fn selected_delete_needs_its_own_confirmation_and_exact_plan() {
    let a = trash_item("trash:///a.txt", None, None);
    let b = trash_item("trash:///b.txt", None, None);
    let backend = TestTrash::with(vec![a.clone(), b.clone()]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::DeleteSelected {
        items: vec![a.identity().clone()],
    });
    assert!(EmptyConfirmation::for_plan(&plan).is_none());
    assert!(plan.selected_confirmation().is_some());
    assert_eq!(
        operations
            .execute(
                &plan,
                &Decisions::new(Vec::new()),
                &gio::Cancellable::new(),
                |_| {}
            )
            .unwrap_err(),
        ExecuteError::ConfirmationRequired
    );
    assert!(backend.deleted().is_empty());

    let token = SelectedConfirmation::for_plan(&plan).unwrap();
    let different = operations.plan(&Request::DeleteSelected {
        items: vec![a.identity().clone(), b.identity().clone()],
    });
    assert_eq!(
        operations
            .execute_selected(&different, token, &gio::Cancellable::new(), |_| {})
            .unwrap_err(),
        ExecuteError::ConfirmationMismatch
    );
    assert!(backend.deleted().is_empty());

    let empty = operations.plan(&Request::EmptyTrash);
    assert!(SelectedConfirmation::for_plan(&empty).is_none());
    let empty_token = EmptyConfirmation::for_plan(&empty).unwrap();
    assert_eq!(
        operations
            .execute_empty(&plan, empty_token, &gio::Cancellable::new(), |_| {})
            .unwrap_err(),
        ExecuteError::NotAnEmptyPlan
    );
}

#[test]
fn selected_delete_rejects_an_empty_or_inconsistent_snapshot() {
    let a = trash_item("trash:///a.txt", None, None);
    let backend = TestTrash::with(vec![a.clone()]);
    let operations = FileOperations::with_trash_backend(Box::new(backend));
    let empty = operations.plan(&Request::DeleteSelected { items: Vec::new() });
    assert!(empty.problem().is_some());
    assert_eq!(empty.steps().len(), 0);

    let duplicate = operations.plan(&Request::DeleteSelected {
        items: vec![a.identity().clone(), a.identity().clone()],
    });
    assert_eq!(duplicate.steps().len(), 1);
    assert!(duplicate.problem().is_none());

    let replacement =
        trash_item_with_fingerprint("trash:///a.txt", None, None, Some("generation-2"));
    let inconsistent = operations.plan(&Request::DeleteSelected {
        items: vec![a.identity().clone(), replacement.identity().clone()],
    });
    assert!(inconsistent.problem().is_some());
    assert_eq!(inconsistent.steps().len(), 0);
}

#[test]
fn a_restore_records_the_actual_path_for_undo() {
    // The executor itself is exercised in tests/trash_browser.rs with a
    // filesystem backend. Here the plan's destination is the actual one,
    // including a Keep Both name.
    let scratch = Scratch::new("restore-undo-plan");
    let folder = scratch.join("folder");
    fs::create_dir_all(&folder).unwrap();
    let target = folder.join("a.txt");
    write(&target, "old");
    let item = trash_item("trash:///a.txt", Some(&target), None);
    let (mut operations, _) = restored_operations(&scratch, vec![item.clone()]);
    let plan = operations.plan(&Request::Restore {
        items: vec![item.identity().clone()],
    });
    let mut decisions = Decisions::from_plan(&plan);
    decisions.answer(
        ItemKey::Trash(item.identity().uri().clone()),
        Decision::KeepBoth,
        false,
    );
    let report = operations
        .execute(&plan, &decisions, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded());
    let actual = folder.join("a (copy).txt");
    assert_eq!(report.items[0].target.as_deref(), Some(actual.as_path()));

    let undo = operations.plan(&Request::Undo);
    assert_eq!(undo.steps().len(), 1);
    assert_eq!(undo.steps()[0].action, Action::Trash);
    assert_eq!(undo.steps()[0].source.as_deref(), Some(actual.as_path()));
}

#[test]
fn topdir_relative_original_paths_resolve_against_the_mount() {
    use crate::fileops::trashinfo::resolve_original;
    let home = PathBuf::from("/home/kyle");
    let home_trash = home.join(".local/share/Trash");
    assert_eq!(
        resolve_original(&home_trash, &home_trash, Path::new("/home/kyle/a")),
        PathBuf::from("/home/kyle/a")
    );
    assert_eq!(
        resolve_original(
            Path::new("/media/usb/.Trash-1000"),
            &home_trash,
            Path::new("docs/a.txt")
        ),
        PathBuf::from("/media/usb/docs/a.txt")
    );
    assert_eq!(
        resolve_original(
            Path::new("/media/usb/.Trash/1000"),
            &home_trash,
            Path::new("docs/a.txt")
        ),
        PathBuf::from("/media/usb/docs/a.txt")
    );
}

#[test]
fn names_are_checked_against_the_rules() {
    assert!(is_valid_name("file.txt"));
    assert!(is_valid_name("folder"));
    assert!(is_valid_name(&"a".repeat(255)));

    assert!(!is_valid_name(""));
    assert!(!is_valid_name("a/b"));
    assert!(!is_valid_name("a\0b"));
    assert!(!is_valid_name("."));
    assert!(!is_valid_name(".."));
    assert!(!is_valid_name(&"a".repeat(256)));
}

#[test]
fn copy_names_add_copy_then_numbers() {
    let file = |name: &str, number| copy_name(OsStr::new(name), number, false);
    let folder = |name: &str, number| copy_name(OsStr::new(name), number, true);
    assert_eq!(file("file.txt", 0), "file (copy).txt");
    assert_eq!(file("file.txt", 1), "file (copy 2).txt");
    assert_eq!(file("README", 0), "README (copy)");
    assert_eq!(file(".bashrc", 0), ".bashrc (copy)");
    assert_eq!(file("v1.2.txt", 0), "v1.2 (copy).txt");
    assert_eq!(folder("folder", 0), "folder (copy)");
    assert_eq!(folder("folder", 2), "folder (copy 3)");
    // A folder has no extension, whatever its name looks like.
    assert_eq!(folder("Project v1.2", 0), "Project v1.2 (copy)");
    assert_eq!(folder("site.tar.gz", 1), "site.tar.gz (copy 2)");
    // A tar's compression belongs to its extension.
    assert_eq!(file("a.tar.gz", 0), "a (copy).tar.gz");
    assert_eq!(file("a.b.TAR.Zst", 1), "a.b (copy 2).TAR.Zst");
    assert_eq!(file("tar.gz", 0), "tar (copy).gz");
    assert_eq!(file(".tar.gz", 0), ".tar (copy).gz");
}

#[test]
fn a_long_copy_name_is_shortened_to_fit() {
    for (name, number, is_folder, ending) in [
        (format!("{}.txt", "n".repeat(250)), 0, false, " (copy).txt"),
        (
            format!("{}.txt", "é".repeat(125)),
            11,
            false,
            " (copy 12).txt",
        ),
        (
            format!("x{}.tar.gz", "é".repeat(123)),
            0,
            false,
            " (copy).tar.gz",
        ),
        ("ü".repeat(127), 0, true, " (copy)"),
        // What looks like an extension is most of the name.
        (format!("a.{}", "b".repeat(253)), 0, false, " (copy)"),
    ] {
        let copy = copy_name(OsStr::new(&name), number, is_folder);
        // Still UTF-8: no letter is cut in half.
        let copy = copy.to_str().expect("whole letters");
        assert!((253..=255).contains(&copy.len()), "{} bytes", copy.len());
        assert!(copy.ends_with(ending), "{copy}");
        assert!(name.starts_with(&copy[..copy.len() - ending.len()]));
    }
}

#[test]
fn compress_names_add_or_replace_one_archive_extension() {
    use crate::archive::ArchiveKind;
    let zip = |name| compress_file_name(name, ArchiveKind::Zip);
    let sevenz = |name| compress_file_name(name, ArchiveKind::SevenZ);
    let targz = |name| compress_file_name(name, ArchiveKind::TarGz);
    let tarxz = |name| compress_file_name(name, ArchiveKind::TarXz);

    assert_eq!(zip("photos"), "photos.zip");
    assert_eq!(zip("photos.zip"), "photos.zip");
    assert_eq!(zip("photos.ZIP"), "photos.ZIP");
    assert_eq!(sevenz("photos"), "photos.7z");
    assert_eq!(sevenz("photos.zip"), "photos.7z");
    assert_eq!(targz("photos.tar"), "photos.tar.gz");
    assert_eq!(targz("photos.tar.gz"), "photos.tar.gz");
    assert_eq!(targz("photos.tgz"), "photos.tar.gz");
    assert_eq!(tarxz("photos.tar.gz"), "photos.tar.xz");
    assert_eq!(tarxz("photos"), "photos.tar.xz");
    assert_eq!(zip("a.tar.bz2"), "a.zip");
    assert_eq!(zip(" archive "), " archive .zip");

    // An invalid name is left alone so planning refuses it with the ordinary
    // name error instead of quietly moving the archive into a subfolder.
    assert_eq!(zip("a/b"), "a/b");
    assert_eq!(zip(""), "");
    assert_eq!(zip("."), ".");
    assert_eq!(zip(".."), "..");
}

#[test]
fn compress_default_names_follow_one_item_or_the_parent() {
    let scratch = Scratch::new("compress-defaults");
    let file = scratch.join("report.pdf");
    let folder = scratch.join("photos");
    write(&file, "report");
    fs::create_dir(&folder).unwrap();
    let nested = folder.join("one.jpg");
    let second = folder.join("two.jpg");
    write(&nested, "photo");
    write(&second, "photo");

    assert_eq!(default_compress_stem(&[file]), "report");
    assert_eq!(
        default_compress_stem(std::slice::from_ref(&folder)),
        "photos"
    );
    assert_eq!(
        default_compress_stem(&[nested.clone(), second.clone()]),
        "photos"
    );

    let root_file = PathBuf::from("/report.pdf");
    assert_eq!(default_compress_stem(&[root_file]), "report");
    assert_eq!(
        default_compress_stem(&[PathBuf::from("/one"), PathBuf::from("/two")]),
        "Archive"
    );

    // A folder is named as it is, dots included; a file loses only the last
    // extension, or its whole archive extension.
    let dotted = scratch.join("notes.2026");
    fs::create_dir(&dotted).unwrap();
    assert_eq!(default_compress_stem(&[dotted]), "notes.2026");
    assert_eq!(
        default_compress_stem(&[PathBuf::from("/tmp/archive.tar.gz")]),
        "archive"
    );
    assert_eq!(
        default_compress_stem(&[PathBuf::from("/tmp/Photos.ZIP")]),
        "Photos"
    );
}

#[test]
fn compress_planning_refuses_mixed_parents_admin_and_a_taken_name() {
    use crate::archive::ArchiveKind;
    let scratch = Scratch::new("compress-plan");
    let one = scratch.join("one");
    let two = scratch.join("sub/two");
    fs::create_dir(&one).unwrap();
    fs::create_dir_all(&two).unwrap();
    write(&one.join("a.txt"), "a");
    write(&two.join("b.txt"), "b");

    let operations = FileOperations::new();
    let mixed = operations.plan(&Request::Compress {
        paths: vec![one.join("a.txt"), two.join("b.txt")],
        name: "mix.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    });
    assert_eq!(
        mixed.problem(),
        Some("Compress needs every selected item in one folder.")
    );
    assert!(mixed.steps().is_empty());

    let admin = operations.plan(&Request::Compress {
        paths: vec![one.join("a.txt")],
        name: "admin.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::Admin,
    });
    assert_eq!(
        admin.problem(),
        Some("Compress isn't available in an administrator tab.")
    );

    write(&one.join("taken.zip"), "already here");
    let taken = operations.plan(&Request::Compress {
        paths: vec![one.join("a.txt")],
        name: "taken.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    });
    assert_eq!(taken.steps().len(), 1);
    assert_eq!(taken.steps()[0].action, Action::Compress);
    assert_eq!(taken.steps()[0].conflict, Some(Conflict::NameTaken));
    assert_eq!(
        taken.steps()[0].target.as_deref(),
        Some(one.join("taken.zip").as_path())
    );

    let missing = operations.plan(&Request::Compress {
        paths: vec![one.join("gone.txt")],
        name: "gone.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    });
    assert_eq!(missing.steps()[0].conflict, Some(Conflict::MissingSource));

    let invalid = operations.plan(&Request::Compress {
        paths: vec![one.join("a.txt")],
        name: "bad/name.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    });
    assert_eq!(invalid.steps()[0].conflict, Some(Conflict::InvalidName));
}

// ---------------------------------------------------------------------------
// Request mapping
// ---------------------------------------------------------------------------

#[test]
fn every_files_command_maps_to_its_request() {
    assert_eq!(
        request_for(&check("file.trash", &[("paths", "/tmp/a")]))
            .unwrap()
            .unwrap(),
        Request::Trash {
            scope: Scope::User,
            paths: vec![PathBuf::from("/tmp/a")]
        }
    );
    assert_eq!(
        request_for(&check(
            "file.copy",
            &[("paths", "/tmp/a"), ("to", "/tmp/b")]
        ))
        .unwrap()
        .unwrap(),
        Request::Copy {
            scope: Scope::User,
            target_scope: Scope::User,
            paths: vec![PathBuf::from("/tmp/a")],
            to: PathBuf::from("/tmp/b"),
            helper: false
        }
    );
    assert_eq!(
        request_for(&check(
            "file.move",
            &[("paths", "/tmp/a"), ("paths", "/tmp/c"), ("to", "/tmp/b")]
        ))
        .unwrap()
        .unwrap(),
        Request::Move {
            scope: Scope::User,
            target_scope: Scope::User,
            paths: vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/c")],
            to: PathBuf::from("/tmp/b"),
        }
    );
    assert_eq!(
        request_for(&check(
            "file.compress",
            &[("paths", "/tmp/a"), ("paths", "/tmp/c"), ("name", "photos")]
        ))
        .unwrap()
        .unwrap(),
        Request::Compress {
            scope: Scope::User,
            paths: vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/c")],
            name: "photos.zip".to_string(),
            kind: crate::archive::ArchiveKind::Zip,
        }
    );
    for (format, kind) in [
        ("zip", crate::archive::ArchiveKind::Zip),
        ("7z", crate::archive::ArchiveKind::SevenZ),
        ("tar.gz", crate::archive::ArchiveKind::TarGz),
        ("tar.xz", crate::archive::ArchiveKind::TarXz),
    ] {
        assert_eq!(
            request_for(&check(
                "file.compress",
                &[
                    ("paths", "/tmp/a"),
                    ("name", "photos.tar"),
                    ("format", format)
                ]
            ))
            .unwrap()
            .unwrap(),
            Request::Compress {
                scope: Scope::User,
                paths: vec![PathBuf::from("/tmp/a")],
                name: format!("photos.{}", kind.extension()),
                kind,
            },
            "{format}"
        );
    }
    assert_eq!(
        request_for(&check("file.rename", &[("path", "/tmp/a"), ("name", "b")]))
            .unwrap()
            .unwrap(),
        Request::Rename {
            scope: Scope::User,
            path: PathBuf::from("/tmp/a"),
            name: "b".to_string(),
        }
    );
    assert_eq!(
        request_for(&check(
            "file.new-folder",
            &[("name", "new"), ("in", "/tmp")]
        ))
        .unwrap()
        .unwrap(),
        Request::NewFolder {
            scope: Scope::User,
            name: "new".to_string(),
            in_folder: PathBuf::from("/tmp"),
        }
    );
    assert_eq!(
        request_for(&check(
            "file.new-file",
            &[("name", "empty.txt"), ("in", "/tmp")]
        ))
        .unwrap()
        .unwrap(),
        Request::NewFile {
            scope: Scope::User,
            name: "empty.txt".to_string(),
            in_folder: PathBuf::from("/tmp"),
        }
    );
    assert_eq!(
        request_for(&check("file.undo", &[])).unwrap().unwrap(),
        Request::Undo
    );
    assert_eq!(
        request_for(&check(
            "trash.delete-permanently",
            &[("items", "trash:///a.txt"), ("items", "trash:///b.txt")]
        ))
        .unwrap()
        .unwrap(),
        Request::DeleteSelected {
            items: vec![
                TrashIdentity::new(TrashUri::parse("trash:///a.txt").unwrap(), None, None, None),
                TrashIdentity::new(TrashUri::parse("trash:///b.txt").unwrap(), None, None, None),
            ],
        }
    );
}

#[test]
fn a_command_outside_the_file_operations_is_not_a_request() {
    assert_eq!(
        request_for(&check("nav.go", &[("path", "/tmp")])).unwrap(),
        None
    );
    assert_eq!(request_for(&check("preview.save", &[])).unwrap(), None);
}

#[test]
fn request_mapping_refuses_unfilled_context_paths() {
    // Ui validation allows the context paths to be omitted; the handler must
    // fill them. request_for refuses rather than guessing.
    let error = request_for(&check("file.trash", &[])).unwrap_err();
    assert_eq!(error, RequestError::MissingArgument("paths"));

    let error = request_for(&check("file.rename", &[("name", "b")])).unwrap_err();
    assert_eq!(error, RequestError::MissingArgument("path"));

    let error = request_for(&check("file.new-folder", &[("name", "new")])).unwrap_err();
    assert_eq!(error, RequestError::MissingArgument("in"));

    let error = request_for(&check("file.new-file", &[("name", "empty.txt")])).unwrap_err();
    assert_eq!(error, RequestError::MissingArgument("in"));
}

#[test]
fn compress_writes_archives_that_a1_lists_back() {
    use crate::archive::{ArchiveKind, list};
    let scratch = Scratch::new("compress-run");
    let base = scratch.join("photos");
    fs::create_dir_all(base.join("sub")).unwrap();
    write(&base.join("a.txt"), "hello");
    write(&base.join("sub/b.txt"), "deeper");

    let mut operations = FileOperations::new();
    for (kind, name) in [
        (ArchiveKind::Zip, "photos.zip"),
        (ArchiveKind::TarGz, "photos.tar.gz"),
    ] {
        let request = Request::Compress {
            paths: vec![base.join("a.txt"), base.join("sub")],
            name: name.to_string(),
            kind,
            scope: Scope::User,
        };
        let plan = operations.plan(&request);
        assert!(plan.problem().is_none(), "{:?}", plan.problem());
        assert!(plan.steps()[0].conflict.is_none());
        let report = run(
            &mut operations,
            &request,
            &Decisions::new(Vec::new()),
            &gio::Cancellable::new(),
        );
        assert!(report.all_succeeded(), "{:?}", report.lines());
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].action, Action::Compress);

        let dest = base.join(name);
        assert_eq!(report.items[0].target.as_deref(), Some(dest.as_path()));
        let index = list(&dest, &crate::archive::ReadOptions::default(), &|| false).unwrap();
        assert_eq!(
            index.entry(Path::new("a.txt")).map(|entry| entry.size),
            Some(5),
            "{name}"
        );
        assert_eq!(
            index.entry(Path::new("sub/b.txt")).map(|entry| entry.size),
            Some(6),
            "{name}"
        );
    }
    assert_eq!(operations.undo_len(), 2);
}

#[test]
fn a_conflicted_compress_plan_never_writes_through_the_conflict() {
    use crate::archive::ArchiveKind;
    let scratch = Scratch::new("compress-conflict-run");
    let base = scratch.join("docs");
    fs::create_dir(&base).unwrap();
    write(&base.join("a.txt"), "hello");
    write(&base.join("taken.zip"), "keep me");

    let mut operations = FileOperations::new();
    let request = Request::Compress {
        paths: vec![base.join("a.txt")],
        name: "taken.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    };
    let report = run(
        &mut operations,
        &request,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("the name is taken".to_string())
    );
    assert_eq!(read(&base.join("taken.zip")), "keep me");
    assert_eq!(operations.undo_len(), 0);
}

#[test]
fn a_cancelled_compress_leaves_no_archive_or_temp_file() {
    use crate::archive::ArchiveKind;
    let scratch = Scratch::new("compress-cancel");
    let base = scratch.join("big");
    fs::create_dir(&base).unwrap();

    // Random bytes do not compress quickly, so the cancel below lands while
    // the writer is running rather than before it starts.
    let mut bytes = vec![0u8; 16 << 20];
    let mut state = 0x1234_5678u32;
    for byte in &mut bytes {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = (state >> 24) as u8;
    }
    fs::write(base.join("random.bin"), &bytes).unwrap();

    let request = Request::Compress {
        paths: vec![base.join("random.bin")],
        name: "random.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    };
    let plan = FileOperations::new().plan(&request);
    let cancellable = gio::Cancellable::new();
    let from_thread = cancellable.clone();
    let cancelled = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        from_thread.cancel();
    });

    let mut operations = FileOperations::new();
    let report = operations
        .execute(&plan, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap();
    cancelled.join().unwrap();

    assert!(report.cancelled);
    assert!(
        report
            .items
            .iter()
            .all(|item| item.outcome == ItemOutcome::Cancelled)
    );
    assert!(!base.join("random.zip").exists());
    for entry in fs::read_dir(&base).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !name.to_string_lossy().contains("gimbal-part"),
            "temp archive left: {name:?}"
        );
    }
}

#[test]
fn compress_undo_is_refused_after_the_archive_changed() {
    use crate::archive::ArchiveKind;
    let scratch = Scratch::new("compress-undo-changed");
    let base = scratch.join("docs");
    fs::create_dir(&base).unwrap();
    write(&base.join("a.txt"), "hello");

    let mut operations = FileOperations::new();
    let request = Request::Compress {
        paths: vec![base.join("a.txt")],
        name: "docs.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    };
    let report = run(
        &mut operations,
        &request,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded());

    let fresh = operations.plan(&Request::Undo);
    assert_eq!(fresh.steps()[0].action, Action::Trash);
    assert!(fresh.steps()[0].conflict.is_none());

    write(&base.join("docs.zip"), "no longer the archive");
    let changed = operations.plan(&Request::Undo);
    assert_eq!(changed.steps()[0].conflict, Some(Conflict::Changed));
}

// ---------------------------------------------------------------------------
// P2bf: extraction
// ---------------------------------------------------------------------------

fn make_zip(base: &Path, name: &str, sources: &[PathBuf]) -> PathBuf {
    let dest = base.join(name);
    crate::archive::create(
        ArchiveKind::Zip,
        sources,
        base,
        &dest,
        crate::archive::CreateOptions::default(),
        &|| false,
        &mut |_| {},
    )
    .expect("create the test archive");
    dest
}

fn extract_request(archive: &Path, to: &Path) -> Request {
    Request::Extract {
        archive: archive.to_path_buf(),
        entries: Vec::new(),
        to: to.to_path_buf(),
        wrap: None,
        scope: Scope::User,
    }
}

/// A one-entry AES zip, made by the crate itself.
fn make_aes_zip(path: &Path, password: &str) {
    let file = fs::File::create(path).unwrap();
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .name(b"secret.txt")
        .compression_method(CompressionMethod::Deflated)
        .with_aes_encryption(AesMode::Aes256, password);
    zip.start_file_with_options(options).unwrap();
    std::io::Write::write_all(&mut zip, b"the aes payload").unwrap();
    zip.finish().unwrap();
}

fn all(plan: &Plan, decision: Decision) -> Decisions {
    let mut decisions = Decisions::from_plan(plan);
    for step in plan.decisions() {
        if let Some(key) = step.decision_key() {
            decisions.answer(key, decision, true);
        }
    }
    decisions
}

fn temp_files_under(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![directory.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains(".gimbal-extract-"))
            {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn file_extract_and_copy_sources_build_the_requests_the_brief_names() {
    let scratch = Scratch::new("extract-requests");
    let source = scratch.join("photos");
    fs::create_dir_all(&source).unwrap();
    write(&source.join("a.txt"), "one");
    let archive = make_zip(&scratch.path, "photos.zip", std::slice::from_ref(&source));
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();

    let archive_text = archive.to_string_lossy().into_owned();
    let dest_text = dest.to_string_lossy().into_owned();
    let here = request_for(&check("file.extract", &[("paths", &archive_text)]))
        .unwrap()
        .unwrap();
    assert_eq!(here, extract_request(&archive, &scratch.path));

    let to = request_for(&check(
        "file.extract",
        &[("paths", &archive_text), ("to", &dest_text)],
    ))
    .unwrap()
    .unwrap();
    assert_eq!(to, extract_request(&archive, &dest));

    // A copy whose sources are rows inside the archive is an Extract with
    // those inner paths and no wrap.
    let inside = archive.join("photos/a.txt");
    let inside_text = inside.to_string_lossy().into_owned();
    let request = request_for(&check(
        "file.copy",
        &[("paths", &inside_text), ("to", &dest_text)],
    ))
    .unwrap()
    .unwrap();
    assert_eq!(
        request,
        Request::Extract {
            archive: archive.clone(),
            entries: vec![OsString::from("photos/a.txt")],
            to: dest.clone(),
            wrap: None,
            scope: Scope::User,
        }
    );

    // Extract To… on a row inside the archive extracts that one entry.
    let row = request_for(&check(
        "file.extract",
        &[("paths", &inside_text), ("to", &dest_text)],
    ))
    .unwrap()
    .unwrap();
    assert_eq!(
        row,
        Request::Extract {
            archive: archive.clone(),
            entries: vec![OsString::from("photos/a.txt")],
            to: dest.clone(),
            wrap: None,
            scope: Scope::User,
        }
    );

    // Two archives, and a mix, are one sentence.
    let second = make_zip(&scratch.path, "second.zip", std::slice::from_ref(&source));
    let second_inside = second.join("photos/a.txt");
    let second_inside_text = second_inside.to_string_lossy().into_owned();
    let error = request_for(&check(
        "file.copy",
        &[
            ("paths", &inside_text),
            ("paths", &second_inside_text),
            ("to", &dest_text),
        ],
    ))
    .unwrap_err();
    assert!(error.to_string().contains("one archive"));
    let real = scratch.join("real.txt");
    write(&real, "real");
    let real_text = real.to_string_lossy().into_owned();
    let error = request_for(&check(
        "file.copy",
        &[
            ("paths", &inside_text),
            ("paths", &real_text),
            ("to", &dest_text),
        ],
    ))
    .unwrap_err();
    assert!(error.to_string().contains("one archive"));
}

#[test]
fn the_smart_rule_wraps_only_when_the_archive_has_several_roots() {
    let scratch = Scratch::new("extract-smart-rule");
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let operations = FileOperations::new();

    let folder = scratch.join("photos");
    fs::create_dir_all(&folder).unwrap();
    write(&folder.join("a.txt"), "one");
    let one_folder = make_zip(&scratch.path, "photos.zip", &[folder]);
    let plan = operations.plan(&extract_request(&one_folder, &dest));
    assert!(plan.problem().is_none(), "{:?}", plan.problem());
    assert_eq!(plan.steps().len(), 1);
    assert_eq!(
        plan.steps()[0].target.as_deref(),
        Some(dest.join("photos").as_path())
    );
    assert_eq!(
        plan.request(),
        &extract_request(&one_folder, &dest),
        "one root item is not wrapped"
    );

    let file = scratch.join("one.txt");
    write(&file, "one");
    let one_file = make_zip(&scratch.path, "one.zip", &[file]);
    let plan = operations.plan(&extract_request(&one_file, &dest));
    assert_eq!(
        plan.steps()[0].target.as_deref(),
        Some(dest.join("one.txt").as_path())
    );

    let a = scratch.join("a.txt");
    let b = scratch.join("b.txt");
    write(&a, "a");
    write(&b, "b");
    let several = make_zip(&scratch.path, "a.tar.gz", &[a, b]);
    let plan = operations.plan(&extract_request(&several, &dest));
    assert_eq!(plan.steps().len(), 1, "the wrap folder is one step");
    assert_eq!(
        plan.steps()[0].target.as_deref(),
        Some(dest.join("a").as_path())
    );
    assert_eq!(
        plan.request(),
        &Request::Extract {
            archive: several.clone(),
            entries: Vec::new(),
            to: dest.clone(),
            wrap: Some(OsString::from("a")),
            scope: Scope::User,
        }
    );

    // A taken wrap name gets `a (2)`.
    fs::create_dir_all(dest.join("a")).unwrap();
    let plan = operations.plan(&extract_request(&several, &dest));
    assert_eq!(
        plan.steps()[0].target.as_deref(),
        Some(dest.join("a (2)").as_path())
    );
}

#[test]
fn extract_planning_refuses_admin_inside_archives_and_bad_archives() {
    let scratch = Scratch::new("extract-refusals");
    let source = scratch.join("a.txt");
    write(&source, "one");
    let archive = make_zip(&scratch.path, "a.zip", &[source]);
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let operations = FileOperations::new();

    let admin = operations.plan(&Request::Extract {
        archive: archive.clone(),
        entries: Vec::new(),
        to: dest.clone(),
        wrap: None,
        scope: Scope::Admin,
    });
    assert!(admin.problem().unwrap().contains("administrator tab"));

    let inside = operations.plan(&extract_request(&archive, &archive.join("dest")));
    assert!(inside.problem().unwrap().contains("inside an archive"));

    let damaged = scratch.join("damaged.zip");
    write(&damaged, "not a zip");
    let damaged_plan = operations.plan(&extract_request(&damaged, &dest));
    assert!(damaged_plan.problem().is_some());

    let missing = operations.plan(&extract_request(&scratch.join("missing.zip"), &dest));
    assert!(missing.problem().unwrap().contains("missing"));
}

#[test]
fn extract_here_and_extract_to_write_the_contents_a1_lists() {
    let scratch = Scratch::new("extract-run");
    let photos = scratch.join("photos");
    fs::create_dir_all(&photos).unwrap();
    write(&photos.join("a.txt"), "alpha");
    write(&photos.join("b.txt"), "beta");
    let archive = make_zip(&scratch.path, "photos.zip", &[photos]);
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let mut operations = FileOperations::new();

    let report = run(
        &mut operations,
        &extract_request(&archive, &dest),
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&dest.join("photos/a.txt")), "alpha");
    assert_eq!(read(&dest.join("photos/b.txt")), "beta");

    // Several roots wrap in a folder named after the archive.
    let a = scratch.join("one.txt");
    let b = scratch.join("two.txt");
    write(&a, "1");
    write(&b, "2");
    let several = make_zip(&scratch.path, "mixed.tar.gz", &[a, b]);
    let report = run(
        &mut operations,
        &extract_request(&several, &dest),
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&dest.join("mixed/one.txt")), "1");
    assert_eq!(read(&dest.join("mixed/two.txt")), "2");

    // Extract To… uses the same rule elsewhere.
    let elsewhere = scratch.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let report = run(
        &mut operations,
        &extract_request(&several, &elsewhere),
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded());
    assert_eq!(read(&elsewhere.join("mixed/one.txt")), "1");
    assert!(temp_files_under(&dest).is_empty());
    assert!(temp_files_under(&elsewhere).is_empty());
}

#[test]
fn copying_two_entries_out_uses_their_own_names_not_the_archive_path() {
    let scratch = Scratch::new("extract-copy-entries");
    let source = scratch.join("src");
    fs::create_dir_all(source.join("sub")).unwrap();
    write(&source.join("a.txt"), "a");
    write(&source.join("sub/b.txt"), "b");
    let archive = scratch.join("a.zip");
    crate::archive::create(
        ArchiveKind::Zip,
        &[source.join("a.txt"), source.join("sub/b.txt")],
        &source,
        &archive,
        crate::archive::CreateOptions::default(),
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let mut operations = FileOperations::new();
    let request = Request::Extract {
        archive: archive.clone(),
        entries: vec![OsString::from("a.txt"), OsString::from("sub/b.txt")],
        to: dest.clone(),
        wrap: None,
        scope: Scope::User,
    };
    let report = run(
        &mut operations,
        &request,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&dest.join("a.txt")), "a");
    assert_eq!(read(&dest.join("b.txt")), "b");
    assert!(!dest.join("sub").exists());
}

#[test]
fn extract_skip_and_keep_both_answer_a_top_level_item_conflict() {
    let scratch = Scratch::new("extract-conflicts");
    let source = scratch.join("a.txt");
    write(&source, "new");
    let archive = make_zip(&scratch.path, "a.zip", &[source]);

    let skip_dest = scratch.join("skip");
    fs::create_dir_all(&skip_dest).unwrap();
    write(&skip_dest.join("a.txt"), "old");
    let mut operations = FileOperations::new();
    let request = extract_request(&archive, &skip_dest);
    let plan = operations.plan(&request);
    assert_eq!(plan.steps()[0].conflict, Some(Conflict::TargetExists));
    let report = run(
        &mut operations,
        &request,
        &all(&plan, Decision::Skip),
        &gio::Cancellable::new(),
    );
    assert_eq!(read(&skip_dest.join("a.txt")), "old");
    assert_eq!(report.items[0].outcome, ItemOutcome::Skipped);

    let both_dest = scratch.join("both");
    fs::create_dir_all(&both_dest).unwrap();
    write(&both_dest.join("a.txt"), "old");
    let request = extract_request(&archive, &both_dest);
    let plan = operations.plan(&request);
    let report = run(
        &mut operations,
        &request,
        &all(&plan, Decision::KeepBoth),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&both_dest.join("a.txt")), "old");
    assert_eq!(read(&both_dest.join("a (copy).txt")), "new");
}

#[test]
fn an_encrypted_entry_is_refused_with_a1s_sentence() {
    let scratch = Scratch::new("extract-encrypted");
    let archive = scratch.join("enc.zip");
    fs::write(&archive, include_bytes!("../archive/fixtures/enc.zip")).unwrap();
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let operations = FileOperations::new();
    let plan = operations.plan(&extract_request(&archive, &dest));
    assert!(
        plan.problem()
            .is_some_and(|problem| problem.contains("password-protected")),
        "{:?}",
        plan.problem()
    );
    assert!(plan.password_need().is_some());
    assert!(plan.steps().is_empty());
    assert!(fs::read_dir(&dest).unwrap().next().is_none());
}

#[test]
fn a_hostile_archive_is_refused_and_writes_nothing_outside() {
    use std::io::Write as _;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    let scratch = Scratch::new("extract-zip-slip");
    let archive = scratch.join("hostile.zip");
    {
        let file = fs::File::create(&archive).unwrap();
        let mut zip = ZipWriter::new(file);
        for (name, body) in [(&b"../evil"[..], &b"evil"[..]), (b"good.txt", b"good")] {
            zip.start_file_with_options(SimpleFileOptions::default().name(name))
                .unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
    }
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let mut operations = FileOperations::new();
    let report = run(
        &mut operations,
        &extract_request(&archive, &dest),
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(
        report.items.iter().any(|item| matches!(
            &item.outcome,
            ItemOutcome::Refused(reason) if reason.contains("outside the archive")
        )),
        "{:?}",
        report.lines()
    );
    assert!(!scratch.join("evil").exists());
    assert!(dest.join("hostile/good.txt").is_file());
}

#[test]
fn the_archive_cache_sweep_is_old_direct_children_only() {
    let scratch = Scratch::new("archive-cache");
    let outside = scratch.join("outside");
    fs::create_dir_all(&outside).unwrap();
    write(&outside.join("keep.txt"), "keep");
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 60 * 60);

    // The same guards hold for both roots: archive-open and archive-out.
    for name in ["archive-open", "archive-out"] {
        let root = scratch.join(name);
        fs::create_dir_all(&root).unwrap();
        let old = root.join("100-1-0");
        let recent = root.join("100-2-1");
        // An old folder that Gimbal didn't name is never removed.
        let foreign = root.join("notes");
        fs::create_dir_all(&foreign).unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&recent).unwrap();
        write(&old.join("copy.txt"), "old");
        write(&recent.join("copy.txt"), "new");
        // A symlink inside the cache must never let the sweep leave it.
        symlink(&outside, &root.join("link"));

        fs::File::open(&old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        fs::File::open(&foreign)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        let removed = clean_archive_cache(&root, std::time::SystemTime::now());
        assert_eq!(removed, 1, "{name}");
        assert!(!old.exists(), "{name}");
        assert!(recent.exists(), "{name}");
        assert!(foreign.exists(), "{name}");
        assert!(outside.join("keep.txt").is_file(), "{name}");
        assert!(root.join("link").exists(), "{name}");
    }

    // A cache root that is itself a symlink is refused, even when the folder
    // it points at holds old, Gimbal-shaped names.
    let user = scratch.join("user-folder");
    let victim = user.join("200-1-0");
    fs::create_dir_all(&victim).unwrap();
    fs::File::open(&victim)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    let linked_root = scratch.join("linked-archive-open");
    symlink(&user, &linked_root);
    assert_eq!(
        clean_archive_cache(&linked_root, std::time::SystemTime::now()),
        0
    );
    assert!(victim.exists());
}

#[test]
fn an_all_refused_export_plan_shows_a1s_sentence() {
    let scratch = Scratch::new("export-refused");
    let archive = scratch.join("enc.zip");
    fs::write(&archive, include_bytes!("../archive/fixtures/enc.zip")).unwrap();
    let entry = crate::archive::list(&archive, &crate::archive::ReadOptions::default(), &|| false)
        .unwrap()
        .children("")
        .first()
        .expect("the fixture's entry")
        .path
        .clone();
    let request = Request::ExportArchiveEntries {
        archive,
        entries: vec![entry],
        scope: Scope::User,
    };
    let plan = FileOperations::new().plan(&request);
    assert!(plan.steps().is_empty());
    let problem = plan.problem().expect("a refusal");
    assert!(problem.contains("password-protected"), "{problem}");
}

#[test]
fn an_extract_cancel_leaves_finished_entries_and_no_temp_files() {
    use std::io::Write as _;
    let scratch = Scratch::new("extract-cancel");
    let source = scratch.join("big");
    fs::create_dir_all(&source).unwrap();
    // Incompressible bytes make the cancel land inside the decode, as in the
    // compress cancel test.
    let mut state = 0x9e37_79b9u32;
    for index in 0..6 {
        let mut bytes = vec![0u8; 8 << 20];
        for byte in &mut bytes {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (state >> 24) as u8;
        }
        fs::write(source.join(format!("{index}.bin")), &bytes).unwrap();
    }
    let archive = make_zip(&scratch.path, "big.zip", &[source]);
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let request = extract_request(&archive, &dest);
    let plan = FileOperations::new().plan(&request);
    let cancellable = gio::Cancellable::new();
    let from_thread = cancellable.clone();
    let cancelled = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        from_thread.cancel();
    });
    let mut operations = FileOperations::new();
    let report = operations
        .execute(&plan, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap();
    cancelled.join().unwrap();
    assert!(report.cancelled);
    assert!(temp_files_under(&dest).is_empty(), "a temp file was left");
    // Any file that did land is complete; A1 never leaves a half write.
    if let Ok(entries) = fs::read_dir(&dest) {
        for entry in entries.flatten() {
            if entry.path().is_file() {
                assert_eq!(entry.metadata().unwrap().len(), 8 << 20);
            }
        }
    }
    // Whatever landed is in the undo record, so Ctrl+Z would trash the wrap
    // folder (the child trash test proves the actual trash).
    if dest.join("big").is_dir() && temp_files_under(&dest).is_empty() {
        let undo = operations.plan(&Request::Undo);
        assert!(
            undo.steps().iter().any(|step| {
                step.action == Action::Trash
                    && step.source.as_deref() == Some(dest.join("big").as_path())
            }),
            "undo after a cancel names the wrap folder it wrote: {:?}",
            undo.lines()
        );
    }
    let _ = std::io::stdout().flush();
}

const EXTRACT_CHILD_ENV: &str = "GIMBAL_P2BF_EXTRACT_CHILD";
static EXTRACT_CHILD_COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn extract_replace_and_undo_use_a_scratch_trash() {
    let before = real_trash_entries();
    let number = EXTRACT_CHILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME is set"))
        .join(".cache/gimbal-tests")
        .join(format!("p2bf-extract-{}-{number}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("data")).unwrap();
    fs::create_dir_all(base.join("scratch")).unwrap();

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fileops::tests::child_extract_replace_and_undo",
            "--ignored",
            "--nocapture",
        ])
        .env(EXTRACT_CHILD_ENV, "1")
        .env("GIO_USE_VFS", "local")
        .env("XDG_DATA_HOME", base.join("data"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir(base.parent().unwrap());

    assert!(
        output.status.success(),
        "child failed\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert_eq!(
        before,
        real_trash_entries(),
        "Kyle's real Trash changed during the extract undo test"
    );
}

#[test]
#[ignore]
fn child_extract_replace_and_undo() {
    assert_eq!(
        std::env::var(EXTRACT_CHILD_ENV).ok().as_deref(),
        Some("1"),
        "this test only runs as a child of its parent"
    );
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("XDG_DATA_HOME is set"));
    let base = data
        .parent()
        .expect("XDG_DATA_HOME points inside the harness");
    let scratch = base.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let source = scratch.join("a.txt");
    write(&source, "new");
    let archive = make_zip(&scratch, "a.zip", &[source]);
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    write(&dest.join("a.txt"), "old");

    let mut operations = FileOperations::new();
    let request = extract_request(&archive, &dest);
    let plan = operations.plan(&request);
    assert_eq!(plan.steps()[0].conflict, Some(Conflict::TargetExists));
    let report = operations
        .execute(
            &plan,
            &all(&plan, Decision::Replace),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&dest.join("a.txt")), "new");
    assert_eq!(
        fs::read_dir(data.join("Trash/files")).unwrap().count(),
        1,
        "Replace trashed the old target"
    );

    let undo = operations.plan(&Request::Undo);
    assert!(
        undo.steps()
            .iter()
            .any(|step| step.action == Action::Restore)
    );
    let report = operations
        .execute(
            &undo,
            &Decisions::new(Vec::new()),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&dest.join("a.txt")), "old", "undo restored the victim");
    assert_eq!(
        fs::read_dir(data.join("Trash/files")).unwrap().count(),
        1,
        "undo restored the old file and trashed the extracted copy, never deleted it"
    );

    // Undoing a move that replaced something puts both back (it left the
    // replaced item in the Trash before, and used up the undo).
    let moved = scratch.join("from/b.txt");
    let taken = dest.join("b.txt");
    fs::create_dir_all(scratch.join("from")).unwrap();
    write(&moved, "moved");
    write(&taken, "replaced");
    let plan = operations.plan(&Request::Move {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![moved.clone()],
        to: dest.clone(),
    });
    let report = operations
        .execute(
            &plan,
            &all(&plan, Decision::Replace),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&taken), "moved");
    let report = run(
        &mut operations,
        &Request::Undo,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&moved), "moved");
    assert_eq!(read(&taken), "replaced", "undo restored the replaced file");

    // Undo after a wrap extraction removes the new folder through the trash.
    let one = scratch.join("one.txt");
    let two = scratch.join("two.txt");
    write(&one, "1");
    write(&two, "2");
    let several = make_zip(&scratch, "mixed.zip", &[one, two]);
    let wrap_dest = scratch.join("wrap-dest");
    fs::create_dir_all(&wrap_dest).unwrap();
    let request = extract_request(&several, &wrap_dest);
    let report = run(
        &mut operations,
        &request,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert!(wrap_dest.join("mixed/one.txt").is_file());
    let report = run(
        &mut operations,
        &Request::Undo,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert!(!wrap_dest.join("mixed").exists());
    assert!(temp_files_under(&scratch).is_empty());
}

const COMPRESS_CHILD_ENV: &str = "GIMBAL_P2BE_COMPRESS_CHILD";
static COMPRESS_CHILD_COUNTER: AtomicU64 = AtomicU64::new(0);

fn real_trash_entries() -> Vec<(String, String)> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").expect("HOME is set")).join(".local/share")
        });
    let trash = data.join("Trash");
    let mut entries = Vec::new();
    for subdirectory in ["info", "files"] {
        let mut names: Vec<String> = fs::read_dir(trash.join(subdirectory))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        entries.extend(
            names
                .into_iter()
                .map(|name| (subdirectory.to_string(), name)),
        );
    }
    entries
}

/// GIO refuses to trash anything on `/tmp`, and a test must never touch the
/// real Trash. Re-run one ignored test as a child whose XDG_DATA_HOME and
/// scratch folder both sit under `~/.cache/gimbal-tests`.
#[test]
fn compress_undo_trashes_the_archive_in_a_scratch_trash() {
    let before = real_trash_entries();
    let number = COMPRESS_CHILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME is set"))
        .join(".cache/gimbal-tests")
        .join(format!("p2be-compress-{}-{number}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("data")).unwrap();
    fs::create_dir_all(base.join("scratch")).unwrap();

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fileops::tests::child_compress_undo",
            "--ignored",
            "--nocapture",
        ])
        .env(COMPRESS_CHILD_ENV, "1")
        .env("GIO_USE_VFS", "local")
        .env("XDG_DATA_HOME", base.join("data"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir(base.parent().unwrap());

    assert!(
        output.status.success(),
        "child failed\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert_eq!(
        before,
        real_trash_entries(),
        "Kyle's real Trash changed during the compress undo test"
    );
}

#[test]
#[ignore]
fn child_compress_undo() {
    use crate::archive::ArchiveKind;
    assert_eq!(
        std::env::var(COMPRESS_CHILD_ENV).ok().as_deref(),
        Some("1"),
        "this test only runs as a child of its parent"
    );
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("XDG_DATA_HOME is set"));
    let base = data
        .parent()
        .expect("XDG_DATA_HOME points inside the harness");
    let scratch = base.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    write(&scratch.join("a.txt"), "hello");
    write(&scratch.join("b.txt"), "world");

    let mut operations = FileOperations::new();
    let request = Request::Compress {
        paths: vec![scratch.join("a.txt"), scratch.join("b.txt")],
        name: "pair.zip".to_string(),
        kind: ArchiveKind::Zip,
        scope: Scope::User,
    };
    let report = run(
        &mut operations,
        &request,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    let archive = scratch.join("pair.zip");
    assert!(archive.is_file());

    let undo = operations.plan(&Request::Undo);
    assert_eq!(undo.steps()[0].action, Action::Trash);
    assert!(undo.steps()[0].conflict.is_none());
    let report = run(
        &mut operations,
        &Request::Undo,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert!(!archive.exists());
    let trashed = fs::read_dir(data.join("Trash/files")).unwrap().count();
    assert_eq!(trashed, 1, "the archive is in the scratch Trash");
}

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

fn conflicts() -> Vec<ItemKey> {
    vec![
        ItemKey::path("/tmp/a"),
        ItemKey::path("/tmp/b"),
        ItemKey::path("/tmp/c"),
    ]
}

#[test]
fn three_conflicts_are_answered_one_by_one() {
    let mut decisions = Decisions::new(conflicts());
    assert_eq!(decisions.next_unanswered(), Some(&ItemKey::path("/tmp/a")));

    decisions.answer(ItemKey::path("/tmp/a"), Decision::Skip, false);
    assert_eq!(decisions.next_unanswered(), Some(&ItemKey::path("/tmp/b")));

    decisions.answer(ItemKey::path("/tmp/b"), Decision::KeepBoth, false);
    assert_eq!(decisions.next_unanswered(), Some(&ItemKey::path("/tmp/c")));

    decisions.answer(ItemKey::path("/tmp/c"), Decision::Replace, false);
    assert_eq!(decisions.next_unanswered(), None);
    assert!(decisions.is_complete());
    assert_eq!(
        decisions.decision_for(&ItemKey::path("/tmp/a")),
        Some(Decision::Skip)
    );
    assert_eq!(
        decisions.decision_for(&ItemKey::path("/tmp/b")),
        Some(Decision::KeepBoth)
    );
    assert_eq!(
        decisions.decision_for(&ItemKey::path("/tmp/c")),
        Some(Decision::Replace)
    );
}

#[test]
fn the_first_answer_can_apply_to_all() {
    let mut decisions = Decisions::new(conflicts());
    decisions.answer(ItemKey::path("/tmp/a"), Decision::KeepBoth, true);

    for item in conflicts() {
        assert_eq!(decisions.decision_for(&item), Some(Decision::KeepBoth));
    }
    assert_eq!(decisions.next_unanswered(), None);
    assert!(decisions.is_complete());
}

#[test]
fn apply_to_all_does_not_overwrite_an_earlier_answer() {
    let mut decisions = Decisions::new(conflicts());
    decisions.answer(ItemKey::path("/tmp/a"), Decision::Skip, false);
    decisions.answer(ItemKey::path("/tmp/b"), Decision::Replace, true);

    assert_eq!(
        decisions.decision_for(&ItemKey::path("/tmp/a")),
        Some(Decision::Skip)
    );
    assert_eq!(
        decisions.decision_for(&ItemKey::path("/tmp/b")),
        Some(Decision::Replace)
    );
    assert_eq!(
        decisions.decision_for(&ItemKey::path("/tmp/c")),
        Some(Decision::Replace)
    );
}

#[test]
fn cancel_ends_the_questions_at_once() {
    let mut decisions = Decisions::new(conflicts());
    decisions.answer(ItemKey::path("/tmp/a"), Decision::Skip, false);
    decisions.answer(ItemKey::path("/tmp/b"), Decision::Cancel, false);

    assert!(decisions.is_cancelled());
    assert!(decisions.is_complete());
    assert_eq!(decisions.next_unanswered(), None);
    assert_eq!(
        decisions.decision_for(&ItemKey::path("/tmp/c")),
        None,
        "cancel ends the questions without answering the rest"
    );
}

#[test]
fn decisions_cancel_with_apply_to_all_marks_the_run_cancelled() {
    let mut decisions = Decisions::new(conflicts());
    decisions.answer(ItemKey::path("/tmp/a"), Decision::Cancel, true);
    assert!(decisions.is_cancelled());
    assert!(decisions.is_complete());
    assert_eq!(decisions.next_unanswered(), None);
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

#[test]
fn a_copy_with_a_conflict_lists_the_target() {
    let scratch = Scratch::new("plan-conflict");
    let source = scratch.join("a.txt");
    write(&source, "new");
    fs::create_dir(scratch.join("dst")).unwrap();
    write(&scratch.join("dst/a.txt"), "old");

    let operations = FileOperations::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![source.clone()],
        to: scratch.join("dst"),
        helper: false,
    });

    assert_eq!(plan.steps().len(), 1);
    assert_eq!(plan.steps()[0].source, Some(source));
    assert_eq!(plan.steps()[0].target, Some(scratch.join("dst/a.txt")));
    assert_eq!(plan.steps()[0].conflict, Some(Conflict::TargetExists));
    assert!(plan.lines()[1].contains("[the target exists]"));
}

#[test]
fn missing_sources_are_refused_for_their_item() {
    let scratch = Scratch::new("plan-missing");
    fs::create_dir(scratch.join("dst")).unwrap();

    let operations = FileOperations::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![scratch.join("gone.txt")],
        to: scratch.join("dst"),
        helper: false,
    });

    assert_eq!(plan.steps()[0].conflict, Some(Conflict::MissingSource));
    assert!(!plan.steps()[0].conflict.unwrap().needs_decision());
}

#[test]
fn renaming_to_an_invalid_or_taken_name_is_a_conflict() {
    let scratch = Scratch::new("plan-rename");
    let first = scratch.join("a.txt");
    write(&first, "a");
    write(&scratch.join("b.txt"), "b");

    let operations = FileOperations::new();
    let taken = operations.plan(&Request::Rename {
        scope: Scope::User,
        path: first.clone(),
        name: "b.txt".to_string(),
    });
    assert_eq!(taken.steps()[0].conflict, Some(Conflict::NameTaken));

    let invalid = operations.plan(&Request::Rename {
        scope: Scope::User,
        path: first,
        name: "a/b".to_string(),
    });
    assert_eq!(invalid.steps()[0].conflict, Some(Conflict::InvalidName));
}

#[test]
fn a_new_folder_with_a_taken_or_invalid_name_is_a_conflict() {
    let scratch = Scratch::new("plan-new-folder");
    fs::create_dir(scratch.join("taken")).unwrap();

    let operations = FileOperations::new();
    let taken = operations.plan(&Request::NewFolder {
        scope: Scope::User,
        name: "taken".to_string(),
        in_folder: scratch.path.clone(),
    });
    assert_eq!(taken.steps()[0].conflict, Some(Conflict::NameTaken));

    let invalid = operations.plan(&Request::NewFolder {
        scope: Scope::User,
        name: "..".to_string(),
        in_folder: scratch.path.clone(),
    });
    assert_eq!(invalid.steps()[0].conflict, Some(Conflict::InvalidName));
}

#[test]
fn a_new_file_with_an_invalid_name_or_any_existing_target_is_a_conflict() {
    let scratch = Scratch::new("plan-new-file");
    write(&scratch.join("file.txt"), "keep");
    fs::create_dir(scratch.join("folder")).unwrap();
    let dangling = scratch.join("dangling");
    symlink(&scratch.join("missing.txt"), &dangling);

    let operations = FileOperations::new();
    for name in ["", ".", "..", "a/b", "a\0b"] {
        let plan = operations.plan(&Request::NewFile {
            scope: Scope::User,
            name: name.to_string(),
            in_folder: scratch.path.clone(),
        });
        assert_eq!(
            plan.steps()[0].conflict,
            Some(Conflict::InvalidName),
            "{name:?}"
        );
    }

    let missing = operations.plan(&Request::NewFile {
        scope: Scope::User,
        name: "a.txt".to_string(),
        in_folder: scratch.join("missing-folder"),
    });
    assert_eq!(
        missing.steps()[0].conflict,
        Some(Conflict::MissingDestination)
    );

    for name in ["file.txt", "folder", "dangling"] {
        let plan = operations.plan(&Request::NewFile {
            scope: Scope::User,
            name: name.to_string(),
            in_folder: scratch.path.clone(),
        });
        assert_eq!(
            plan.steps()[0].conflict,
            Some(Conflict::NameTaken),
            "{name}"
        );
    }

    // The collision check neither truncated the file nor followed the link.
    assert_eq!(read(&scratch.join("file.txt")), "keep");
    assert_eq!(
        fs::read_link(&dangling).unwrap(),
        scratch.join("missing.txt")
    );
}

#[test]
fn a_new_file_is_zero_bytes_and_a_dry_run_only_reports_the_plan() {
    let scratch = Scratch::new("new-file-run");
    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let request = Request::NewFile {
        scope: Scope::User,
        name: "empty.txt".to_string(),
        in_folder: scratch.path.clone(),
    };

    let dry = operations.dry_run(&request);
    assert!(dry[0].contains("create file empty.txt"));
    assert!(dry[1].contains("new-file"));
    assert!(!scratch.join("empty.txt").exists(), "dry run wrote a file");

    let report = run(
        &mut operations,
        &request,
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert_eq!(report.items[0].outcome, ItemOutcome::Done);
    let metadata = fs::metadata(scratch.join("empty.txt")).expect("created file");
    assert!(metadata.is_file());
    assert_eq!(metadata.len(), 0);
}

#[test]
fn a_name_that_appears_after_planning_is_refused_without_touching_it() {
    let scratch = Scratch::new("new-file-race");
    let target = scratch.join("empty.txt");
    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let request = Request::NewFile {
        scope: Scope::User,
        name: "empty.txt".to_string(),
        in_folder: scratch.path.clone(),
    };

    let plan = operations.plan(&request);
    assert_eq!(plan.steps()[0].conflict, None);
    write(&target, "already here");

    let report = operations
        .execute(&plan, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused(Conflict::NameTaken.text().to_string())
    );
    assert_eq!(read(&target), "already here");
}

#[test]
fn creating_a_file_leaves_the_previous_undo_entry_available() {
    let scratch = Scratch::new("new-file-undo");
    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();

    run(
        &mut operations,
        &Request::NewFolder {
            scope: Scope::User,
            name: "older".to_string(),
            in_folder: scratch.path.clone(),
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert_eq!(operations.undo.len(), 1);

    run(
        &mut operations,
        &Request::NewFile {
            scope: Scope::User,
            name: "empty.txt".to_string(),
            in_folder: scratch.path.clone(),
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert!(scratch.join("empty.txt").is_file());
    assert_eq!(operations.undo.len(), 1);
    assert!(matches!(
        operations.undo[0].kind,
        RecordKind::NewFolder { .. }
    ));
    let undo = operations.plan(&Request::Undo);
    assert_eq!(
        undo.steps()[0].source.as_deref(),
        Some(scratch.join("older").as_path())
    );
}

#[test]
fn a_folder_into_itself_is_refused() {
    let scratch = Scratch::new("plan-into-itself");
    let folder = scratch.join("tree");
    fs::create_dir(&folder).unwrap();
    write(&folder.join("a.txt"), "a");

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![folder.clone()],
        to: folder.clone(),
        helper: false,
    });
    assert_eq!(plan.steps()[0].conflict, Some(Conflict::FolderIntoItself));

    let report = operations
        .execute(&plan, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("the folder is inside itself".to_string())
    );
    assert!(!folder.join("tree").exists());
}

#[test]
fn moving_into_the_folder_an_item_is_already_in_is_refused() {
    let scratch = Scratch::new("plan-already-there");
    let file = scratch.join("a.txt");
    write(&file, "a");

    let operations = FileOperations::new();
    let plan = operations.plan(&Request::Move {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![file],
        to: scratch.path.clone(),
    });
    assert_eq!(plan.steps()[0].conflict, Some(Conflict::AlreadyThere));
}

// ---------------------------------------------------------------------------
// Dry runs and execution
// ---------------------------------------------------------------------------

#[test]
fn a_dry_run_changes_nothing_on_disk() {
    let scratch = Scratch::new("dry-run");
    let source = scratch.join("a.txt");
    write(&source, "new");
    fs::create_dir(scratch.join("dst")).unwrap();
    write(&scratch.join("dst/a.txt"), "old");

    let before = snapshot(&scratch.path);
    let operations = FileOperations::new();
    let lines = operations.dry_run(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![source],
        to: scratch.join("dst"),
        helper: false,
    });
    let after = snapshot(&scratch.path);

    assert_eq!(before, after);
    assert!(lines[0].starts_with("dry run: copy"));
    assert!(lines[1].contains("->"));
    assert!(lines[1].contains("[the target exists]"));
}

#[test]
fn a_folder_tree_with_a_symlink_is_copied_faithfully() {
    let scratch = Scratch::new("copy-tree");
    let tree = scratch.join("tree");
    fs::create_dir_all(tree.join("sub")).unwrap();
    write(&tree.join("file.txt"), "hello");
    write(&tree.join("sub/inner.txt"), "inner");
    symlink(Path::new("file.txt"), &tree.join("link"));
    symlink(Path::new("no-such-target"), &tree.join("dangling"));
    fs::create_dir(scratch.join("dst")).unwrap();

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let report = run(
        &mut operations,
        &Request::Copy {
            scope: Scope::User,
            target_scope: Scope::User,
            paths: vec![tree],
            to: scratch.join("dst"),
            helper: false,
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );

    assert!(report.all_succeeded(), "{:?}", report.lines());
    let copied = scratch.join("dst/tree");
    assert_eq!(read(&copied.join("file.txt")), "hello");
    assert_eq!(read(&copied.join("sub/inner.txt")), "inner");
    assert_eq!(
        fs::read_link(copied.join("link")).unwrap(),
        PathBuf::from("file.txt")
    );
    assert_eq!(
        fs::read_link(copied.join("dangling")).unwrap(),
        PathBuf::from("no-such-target")
    );
    assert!(
        fs::symlink_metadata(copied.join("link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn copying_into_its_own_folder_uses_copy_and_copy_2() {
    let scratch = Scratch::new("copy-own-folder");
    let file = scratch.join("a.txt");
    write(&file, "original");

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();

    let first = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![file.clone()],
        to: scratch.path.clone(),
        helper: false,
    });
    assert_eq!(first.steps()[0].conflict, None);
    assert!(first.steps()[0].keep_both);
    let report = operations
        .execute(&first, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap();
    assert!(report.all_succeeded());

    let second = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![file.clone()],
        to: scratch.path.clone(),
        helper: false,
    });
    let report = operations
        .execute(&second, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap();
    assert!(report.all_succeeded());

    assert_eq!(read(&file), "original");
    assert_eq!(read(&scratch.join("a (copy).txt")), "original");
    assert_eq!(read(&scratch.join("a (copy 2).txt")), "original");
}

#[test]
fn skip_and_keep_both_are_applied_per_item() {
    let scratch = Scratch::new("decisions-skip-keepboth");
    let source = scratch.join("src");
    fs::create_dir(&source).unwrap();
    let a = source.join("a.txt");
    let b = source.join("b.txt");
    write(&a, "new-a");
    write(&b, "new-b");
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();
    write(&destination.join("a.txt"), "old-a");
    write(&destination.join("b.txt"), "old-b");

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![a.clone(), b.clone()],
        to: destination.clone(),
        helper: false,
    });
    assert_eq!(plan.decisions().count(), 2);

    let mut decisions = Decisions::new(plan.decisions().filter_map(Step::decision_key));
    decisions.answer(key(&a), Decision::Skip, false);
    decisions.answer(key(&b), Decision::KeepBoth, false);
    let report = operations
        .execute(&plan, &decisions, &cancellable, |_| {})
        .unwrap();

    assert_eq!(report.items[0].outcome, ItemOutcome::Skipped);
    assert_eq!(report.items[1].outcome, ItemOutcome::Done);
    assert_eq!(read(&destination.join("a.txt")), "old-a");
    assert_eq!(read(&destination.join("b.txt")), "old-b");
    assert_eq!(read(&destination.join("b (copy).txt")), "new-b");
}

#[test]
fn unanswered_conflicts_refuse_the_whole_operation_and_name_the_items() {
    let scratch = Scratch::new("unanswered");
    let source = scratch.join("a.txt");
    write(&source, "new");
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();
    write(&destination.join("a.txt"), "old");

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![source.clone()],
        to: destination.clone(),
        helper: false,
    });
    let error = operations
        .execute(&plan, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap_err();

    assert_eq!(
        error,
        ExecuteError::UnansweredConflicts(vec![ItemKey::path(source)])
    );
    assert!(error.to_string().contains("/tmp/gimbal-p2f-"));
    assert_eq!(read(&destination.join("a.txt")), "old");
}

#[test]
fn a_cancel_decision_runs_nothing() {
    let scratch = Scratch::new("cancel-decision");
    let source = scratch.join("a.txt");
    write(&source, "new");
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();
    write(&destination.join("a.txt"), "old");

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![source.clone()],
        to: destination.clone(),
        helper: false,
    });
    let mut decisions = Decisions::from_plan(&plan);
    decisions.answer(key(&source), Decision::Cancel, false);

    let report = operations
        .execute(&plan, &decisions, &cancellable, |_| {})
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.items[0].outcome, ItemOutcome::Cancelled);
    assert_eq!(read(&destination.join("a.txt")), "old");
}

#[test]
fn a_cancel_partway_still_runs_nothing() {
    let scratch = Scratch::new("cancel-partway");
    let source = scratch.join("src");
    fs::create_dir(&source).unwrap();
    let a = source.join("a.txt");
    let b = source.join("b.txt");
    write(&a, "new-a");
    write(&b, "new-b");
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();
    write(&destination.join("a.txt"), "old-a");
    write(&destination.join("b.txt"), "old-b");

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths: vec![a.clone(), b.clone()],
        to: destination.clone(),
        helper: false,
    });
    let mut decisions = Decisions::from_plan(&plan);
    decisions.answer(key(&a), Decision::Skip, false);
    decisions.answer(key(&b), Decision::Cancel, false);

    let report = operations
        .execute(&plan, &decisions, &cancellable, |_| {})
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.items.len(), 2);
    assert!(
        report
            .items
            .iter()
            .all(|item| item.outcome == ItemOutcome::Cancelled)
    );
    assert_eq!(read(&destination.join("a.txt")), "old-a");
    assert_eq!(read(&destination.join("b.txt")), "old-b");
}

#[test]
fn cancelling_stops_after_the_current_item() {
    let scratch = Scratch::new("cancel-halfway");
    let source = scratch.join("src");
    fs::create_dir(&source).unwrap();
    let mut paths = Vec::new();
    for name in ["a.txt", "b.txt", "c.txt"] {
        let path = source.join(name);
        write(&path, name);
        paths.push(path);
    }
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let plan = operations.plan(&Request::Copy {
        scope: Scope::User,
        target_scope: Scope::User,
        paths,
        to: destination.clone(),
        helper: false,
    });
    let trigger = cancellable.clone();
    let report = operations
        .execute(
            &plan,
            &Decisions::new(Vec::new()),
            &cancellable,
            move |progress| {
                if progress.items_done == 1 {
                    trigger.cancel();
                }
            },
        )
        .unwrap();

    assert!(report.cancelled);
    assert_eq!(report.items[0].outcome, ItemOutcome::Done);
    assert_eq!(report.items[1].outcome, ItemOutcome::Cancelled);
    assert_eq!(report.items[2].outcome, ItemOutcome::Cancelled);
    assert!(destination.join("a.txt").exists());
    assert!(!destination.join("b.txt").exists());
    assert!(!destination.join("c.txt").exists());
}

#[test]
fn a_failed_item_does_not_stop_the_others() {
    let scratch = Scratch::new("partial-failure");
    let source = scratch.join("src");
    fs::create_dir(&source).unwrap();
    let good = source.join("good.txt");
    let bad = source.join("bad.txt");
    write(&good, "good");
    write(&bad, "bad");
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let report = run(
        &mut operations,
        &Request::Copy {
            scope: Scope::User,
            target_scope: Scope::User,
            paths: vec![good, bad.clone()],
            to: destination.clone(),
            helper: false,
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );

    fs::set_permissions(&bad, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(report.items[0].outcome, ItemOutcome::Done);
    assert!(matches!(report.items[1].outcome, ItemOutcome::Failed(_)));
    assert_eq!(read(&destination.join("good.txt")), "good");
    assert!(!destination.join("bad.txt").exists());
}

// ---------------------------------------------------------------------------
// Undo (operations that do not need the trash)
// ---------------------------------------------------------------------------

#[test]
fn undo_a_move_moves_the_item_back() {
    let scratch = Scratch::new("undo-move");
    let source = scratch.join("a.txt");
    write(&source, "a");
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    run(
        &mut operations,
        &Request::Move {
            scope: Scope::User,
            target_scope: Scope::User,
            paths: vec![source.clone()],
            to: destination.clone(),
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert!(!source.exists());
    assert_eq!(read(&destination.join("a.txt")), "a");

    let report = run(
        &mut operations,
        &Request::Undo,
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert!(report.all_succeeded());
    assert_eq!(read(&source), "a");
    assert!(!destination.join("a.txt").exists());
    assert_eq!(operations.undo_len(), 0);
}

#[test]
fn undo_a_rename_renames_it_back() {
    let scratch = Scratch::new("undo-rename");
    let original = scratch.join("a.txt");
    let renamed = scratch.join("b.txt");
    write(&original, "a");

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    run(
        &mut operations,
        &Request::Rename {
            scope: Scope::User,
            path: original.clone(),
            name: "b.txt".to_string(),
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert!(renamed.exists());

    let report = run(
        &mut operations,
        &Request::Undo,
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert!(report.all_succeeded());
    assert_eq!(read(&original), "a");
    assert!(!renamed.exists());
}

#[test]
fn undo_refuses_only_the_item_that_changed() {
    let scratch = Scratch::new("undo-changed");
    let source = scratch.join("src");
    fs::create_dir(&source).unwrap();
    let a = source.join("a.txt");
    let b = source.join("b.txt");
    write(&a, "a");
    write(&b, "b");
    let destination = scratch.join("dst");
    fs::create_dir(&destination).unwrap();

    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    run(
        &mut operations,
        &Request::Move {
            scope: Scope::User,
            target_scope: Scope::User,
            paths: vec![a.clone(), b.clone()],
            to: destination.clone(),
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );

    // The second target changed since the move: it is gone.
    fs::remove_file(destination.join("b.txt")).unwrap();

    let report = run(
        &mut operations,
        &Request::Undo,
        &Decisions::new(Vec::new()),
        &cancellable,
    );

    assert_eq!(report.items[0].outcome, ItemOutcome::Done);
    assert_eq!(
        report.items[1].outcome,
        ItemOutcome::Refused("the source is missing".to_string())
    );
    assert!(a.exists());
    assert!(!b.exists());
}

#[test]
fn undo_with_nothing_on_the_stack_is_an_error() {
    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();
    let plan = operations.plan(&Request::Undo);
    assert!(plan.steps().is_empty());
    if std::env::var("XDG_DATA_HOME").is_ok() {
        // A plan for Undo calls user_data_dir() only through trash lookups;
        // with an empty stack it does not touch it.
    }
    let error = operations
        .execute(&plan, &Decisions::new(Vec::new()), &cancellable, |_| {})
        .unwrap_err();
    assert_eq!(error, ExecuteError::NothingToUndo);
}

#[test]
fn the_undo_stack_keeps_at_most_fifty_records() {
    let scratch = Scratch::new("undo-cap");
    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();

    for index in 0..55 {
        run(
            &mut operations,
            &Request::NewFolder {
                scope: Scope::User,
                name: format!("folder-{index}"),
                in_folder: scratch.path.clone(),
            },
            &Decisions::new(Vec::new()),
            &cancellable,
        );
    }

    assert_eq!(operations.undo_len(), MAX_UNDO);
    assert!(scratch.join("folder-54").is_dir());
}

#[test]
fn new_folder_and_rename_run_and_the_plan_lists_them() {
    let scratch = Scratch::new("new-folder-rename");
    let mut operations = FileOperations::new();
    let cancellable = gio::Cancellable::new();

    let plan = operations.plan(&Request::NewFolder {
        scope: Scope::User,
        name: "made".to_string(),
        in_folder: scratch.path.clone(),
    });
    assert!(plan.lines()[1].contains("new-folder"));
    run(
        &mut operations,
        &Request::NewFolder {
            scope: Scope::User,
            name: "made".to_string(),
            in_folder: scratch.path.clone(),
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert!(scratch.join("made").is_dir());

    let original = scratch.join("made/inner.txt");
    write(&original, "inner");
    run(
        &mut operations,
        &Request::Rename {
            scope: Scope::User,
            path: original.clone(),
            name: "other.txt".to_string(),
        },
        &Decisions::new(Vec::new()),
        &cancellable,
    );
    assert!(scratch.join("made/other.txt").exists());
}

// ---------------------------------------------------------------------------
// Trash info parsing
// ---------------------------------------------------------------------------

#[test]
fn trashinfo_percent_decodes_the_path() {
    let parsed = trashinfo::parse(
        "[Trash Info]\nPath=/tmp/a%20b/%C3%A9/%2Bplus+plus\nDeletionDate=2026-11-02T13:04:05\n",
    )
    .unwrap();
    assert_eq!(
        parsed.path,
        PathBuf::from("/tmp/a b/é/+plus+plus"),
        "percent escapes decode; a literal plus stays a plus"
    );
}

#[test]
fn trashinfo_percent_decodes_non_utf8_paths() {
    let parsed =
        trashinfo::parse("[Trash Info]\nPath=/tmp/caf%E9\nDeletionDate=2026-11-02T13:04:05\n")
            .unwrap();
    assert_eq!(
        parsed.path.as_os_str().as_encoded_bytes(),
        b"/tmp/caf\xe9".as_slice()
    );
}

#[test]
fn trashinfo_reads_both_date_forms() {
    let proper =
        trashinfo::parse("[Trash Info]\nPath=/tmp/a\nDeletionDate=2026-11-02T13:04:05\n").unwrap();
    assert_eq!(proper.deletion_date.year, 2026);
    assert_eq!(proper.deletion_date.month, 11);
    assert_eq!(proper.deletion_date.day, 2);
    assert_eq!(proper.deletion_date.hour, 13);
    assert_eq!(proper.deletion_date.minute, 4);
    assert_eq!(proper.deletion_date.second, 5);

    let example =
        trashinfo::parse("[Trash Info]\nPath=/tmp/a\nDeletionDate=20040831T22:32:08\n").unwrap();
    assert_eq!(example.deletion_date.year, 2004);
    assert_eq!(example.deletion_date.month, 8);
    assert_eq!(example.deletion_date.day, 31);

    let fractional =
        trashinfo::parse("[Trash Info]\nPath=/tmp/a\nDeletionDate=2026-11-02T13:04:05.123\n")
            .unwrap();
    assert_eq!(fractional.deletion_date.second, 5);
}

#[test]
fn trashinfo_reports_a_missing_key_header_or_bad_value() {
    assert_eq!(
        trashinfo::parse("[Trash Info]\nPath=/tmp/a\n").unwrap_err(),
        trashinfo::TrashInfoError::MissingKey("DeletionDate")
    );
    assert_eq!(
        trashinfo::parse("[Trash Info]\nDeletionDate=2026-11-02T13:04:05\n").unwrap_err(),
        trashinfo::TrashInfoError::MissingKey("Path")
    );
    assert_eq!(
        trashinfo::parse("Path=/tmp/a\nDeletionDate=2026-11-02T13:04:05\n").unwrap_err(),
        trashinfo::TrashInfoError::MissingHeader
    );
    assert_eq!(
        trashinfo::parse("[Trash Info]\nPath=/tmp/%zz\nDeletionDate=2026-11-02T13:04:05\n")
            .unwrap_err(),
        trashinfo::TrashInfoError::BadEscape(5)
    );
    assert!(matches!(
        trashinfo::parse("[Trash Info]\nPath=/tmp/a\nDeletionDate=yesterday\n").unwrap_err(),
        trashinfo::TrashInfoError::BadDate(_)
    ));
}

#[test]
fn empty_refuses_a_reused_uri_with_unknown_metadata() {
    let _scratch = Scratch::new("review-empty-reuse");
    let item = trash_item_with_fingerprint("trash:///a.txt", None, None, None);
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();

    // A later object at the same URI with the same (missing) metadata and no
    // object evidence, exactly like a backend that cannot prove sameness.
    backend.state.lock().unwrap().items[0] =
        trash_item_with_fingerprint("trash:///a.txt", None, None, None);

    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("Cannot verify this Trash item is unchanged".to_string())
    );
    assert!(backend.deleted().is_empty());
    assert_eq!(backend.remaining(), vec!["trash:///a.txt"]);
}

#[test]
fn restore_conflicts_with_same_original_need_separate_answers() {
    let scratch = Scratch::new("review-restore-same-original");
    let folder = scratch.join("folder");
    fs::create_dir_all(&folder).unwrap();
    let target = folder.join("same.txt");
    write(&target, "existing");
    let first = trash_item("trash:///first.txt", Some(&target), None);
    let second = trash_item("trash:///second.txt", Some(&target), None);
    let (operations, _) = restored_operations(&scratch, vec![first.clone(), second.clone()]);

    let plan = operations.plan(&Request::Restore {
        items: vec![first.identity().clone(), second.identity().clone()],
    });
    assert_eq!(plan.decisions().count(), 2);
    let mut decisions = Decisions::from_plan(&plan);
    let first_key = decisions.next_unanswered().unwrap().clone();
    decisions.answer(first_key, Decision::Skip, false);
    assert!(
        decisions.next_unanswered().is_some(),
        "the second trashed version still needs its own answer"
    );
}

#[test]
fn same_uri_original_and_date_with_a_different_identity_is_refused() {
    let scratch = Scratch::new("empty-same-metadata-new-object");
    let original = scratch.join("same.txt");
    let item = trash_item_with_fingerprint(
        "trash:///same.txt",
        Some(&original),
        Some(1_700_000_000),
        Some("generation-1"),
    );
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();

    backend.state.lock().unwrap().items[0] = trash_item_with_fingerprint(
        "trash:///same.txt",
        Some(&original),
        Some(1_700_000_000),
        Some("generation-2"),
    );
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("the item changed in the trash".to_string())
    );
    assert!(backend.deleted().is_empty());
    assert_eq!(backend.remaining(), vec!["trash:///same.txt"]);
}

#[test]
fn a_lost_identity_is_refused_before_permanent_deletion() {
    let scratch = Scratch::new("empty-token-loss");
    let original = scratch.join("a.txt");
    let item = trash_item_with_fingerprint(
        "trash:///a.txt",
        Some(&original),
        None,
        Some("generation-1"),
    );
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();

    backend.state.lock().unwrap().items[0] =
        trash_item_with_fingerprint("trash:///a.txt", Some(&original), None, None);
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert_eq!(
        report.items[0].outcome,
        ItemOutcome::Refused("Cannot verify this Trash item is unchanged".to_string())
    );
    assert!(backend.deleted().is_empty());
}

#[test]
fn a_missing_display_date_with_a_stable_fingerprint_still_deletes() {
    let scratch = Scratch::new("empty-missing-date");
    let item = trash_item_with_fingerprint(
        "trash:///a.txt",
        Some(&scratch.join("a.txt")),
        None,
        Some("generation-1"),
    );
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(backend.deleted(), vec!["trash:///a.txt"]);
}

#[test]
fn a_confirmation_for_an_older_plan_is_refused() {
    let scratch = Scratch::new("empty-stale-confirmation");
    let original = scratch.join("a.txt");
    let item = trash_item_with_fingerprint(
        "trash:///a.txt",
        Some(&original),
        Some(1_700_000_000),
        Some("generation-1"),
    );
    let backend = TestTrash::with(vec![item]);
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let old_plan = operations.plan(&Request::EmptyTrash);
    let old_confirmation = EmptyConfirmation::for_plan(&old_plan).unwrap();

    backend.state.lock().unwrap().items[0] = trash_item_with_fingerprint(
        "trash:///a.txt",
        Some(&original),
        Some(1_700_000_000),
        Some("generation-2"),
    );
    let new_plan = operations.plan(&Request::EmptyTrash);
    assert_eq!(
        operations
            .execute_empty(
                &new_plan,
                old_confirmation,
                &gio::Cancellable::new(),
                |_| {}
            )
            .unwrap_err(),
        ExecuteError::ConfirmationMismatch
    );
    assert!(backend.deleted().is_empty());
}

#[test]
fn restore_same_original_skip_then_keep_both_without_apply_all() {
    let scratch = Scratch::new("restore-same-original-skip-keep");
    let folder = scratch.join("folder");
    fs::create_dir_all(&folder).unwrap();
    let target = folder.join("same.txt");
    write(&target, "existing");
    let first = trash_item("trash:///first.txt", Some(&target), None);
    let second = trash_item("trash:///second.txt", Some(&target), None);
    let (mut operations, backend) =
        restored_operations(&scratch, vec![first.clone(), second.clone()]);
    let plan = operations.plan(&Request::Restore {
        items: vec![first.identity().clone(), second.identity().clone()],
    });
    assert_eq!(plan.decisions().count(), 2);

    let mut decisions = Decisions::from_plan(&plan);
    let first_key = decisions.next_unanswered().unwrap().clone();
    assert_eq!(first_key, ItemKey::Trash(first.uri().clone()));
    decisions.answer(first_key, Decision::Skip, false);
    let second_key = decisions.next_unanswered().unwrap().clone();
    assert_eq!(second_key, ItemKey::Trash(second.uri().clone()));
    decisions.answer(second_key, Decision::KeepBoth, false);

    let report = operations
        .execute(&plan, &decisions, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&target), "existing");
    assert_eq!(read(&folder.join("same (copy).txt")), "restored second.txt");
    assert_eq!(backend.remaining(), vec!["trash:///first.txt"]);
}

#[test]
fn restore_earlier_skip_then_apply_all_keep_both_preserves_it() {
    let scratch = Scratch::new("restore-same-original-apply-all");
    let folder = scratch.join("folder");
    fs::create_dir_all(&folder).unwrap();
    let target = folder.join("same.txt");
    write(&target, "existing");
    let first = trash_item("trash:///first.txt", Some(&target), None);
    let second = trash_item("trash:///second.txt", Some(&target), None);
    let (mut operations, backend) =
        restored_operations(&scratch, vec![first.clone(), second.clone()]);
    let plan = operations.plan(&Request::Restore {
        items: vec![first.identity().clone(), second.identity().clone()],
    });

    let mut decisions = Decisions::from_plan(&plan);
    let first_key = decisions.next_unanswered().unwrap().clone();
    decisions.answer(first_key, Decision::Skip, false);
    let second_key = decisions.next_unanswered().unwrap().clone();
    decisions.answer(second_key, Decision::KeepBoth, true);

    let report = operations
        .execute(&plan, &decisions, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(report.items[0].outcome, ItemOutcome::Skipped);
    assert_eq!(read(&folder.join("same (copy).txt")), "restored second.txt");
    assert_eq!(backend.remaining(), vec!["trash:///first.txt"]);
}

#[test]
fn restore_distinct_replace_answers_apply_to_their_own_items() {
    let scratch = Scratch::new("restore-distinct-replace");
    let folder = scratch.join("folder");
    fs::create_dir_all(&folder).unwrap();
    let first_target = folder.join("first.txt");
    let second_target = folder.join("second.txt");
    write(&first_target, "old first");
    write(&second_target, "old second");
    let first = trash_item("trash:///first.txt", Some(&first_target), None);
    let second = trash_item("trash:///second.txt", Some(&second_target), None);
    let (operations, _) = restored_operations(&scratch, vec![first.clone(), second.clone()]);
    let plan = operations.plan(&Request::Restore {
        items: vec![first.identity().clone(), second.identity().clone()],
    });

    let mut decisions = Decisions::from_plan(&plan);
    let first_key = decisions.next_unanswered().unwrap().clone();
    decisions.answer(first_key.clone(), Decision::Replace, false);
    let second_key = decisions.next_unanswered().unwrap().clone();
    decisions.answer(second_key.clone(), Decision::Skip, false);

    assert_eq!(first_key, ItemKey::Trash(first.identity().uri().clone()));
    assert_eq!(second_key, ItemKey::Trash(second.identity().uri().clone()));
    assert_eq!(decisions.decision_for(&first_key), Some(Decision::Replace));
    assert_eq!(decisions.decision_for(&second_key), Some(Decision::Skip));
    assert_eq!(plan.steps()[0].target, Some(first_target));
    assert_eq!(plan.steps()[1].target, Some(second_target));
    // The executor's Replace path trashes the existing target through GIO,
    // which is exercised in tests/trash_browser.rs under scratch XDG data.
}

#[test]
fn restore_same_original_cancel_after_skip_runs_nothing() {
    let scratch = Scratch::new("restore-same-original-cancel");
    let folder = scratch.join("folder");
    fs::create_dir_all(&folder).unwrap();
    let target = folder.join("same.txt");
    write(&target, "existing");
    let first = trash_item("trash:///first.txt", Some(&target), None);
    let second = trash_item("trash:///second.txt", Some(&target), None);
    let (mut operations, backend) =
        restored_operations(&scratch, vec![first.clone(), second.clone()]);
    let plan = operations.plan(&Request::Restore {
        items: vec![first.identity().clone(), second.identity().clone()],
    });

    let mut decisions = Decisions::from_plan(&plan);
    let first_key = decisions.next_unanswered().unwrap().clone();
    decisions.answer(first_key, Decision::Skip, false);
    let second_key = decisions.next_unanswered().unwrap().clone();
    decisions.answer(second_key, Decision::Cancel, false);

    let report = operations
        .execute(&plan, &decisions, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(read(&target), "existing");
    assert_eq!(
        backend.remaining(),
        vec!["trash:///first.txt", "trash:///second.txt"]
    );
}

#[test]
fn trashinfo_keeps_the_first_occurrence_of_a_key() {
    let parsed = trashinfo::parse(
        "[Trash Info]\nPath=/tmp/first\nPath=/tmp/second\nDeletionDate=2026-11-02T13:04:05\nDeletionDate=2027-01-01T00:00:00\n",
    )
    .unwrap();
    assert_eq!(parsed.path, PathBuf::from("/tmp/first"));
    assert_eq!(parsed.deletion_date.year, 2026);
}

#[test]
fn cancellation_during_the_last_empty_item_is_not_a_failure() {
    let item = trash_item("trash:///cancelled.txt", None, None);
    let backend = TestTrash::with(vec![item]);
    backend.state.lock().unwrap().cancel_during_delete = true;
    let mut operations = FileOperations::with_trash_backend(Box::new(backend.clone()));
    let plan = operations.plan(&Request::EmptyTrash);
    let confirmation = EmptyConfirmation::for_plan(&plan).unwrap();
    let report = operations
        .execute_empty(&plan, confirmation, &gio::Cancellable::new(), |_| {})
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.items[0].outcome, ItemOutcome::Cancelled);
    assert!(backend.deleted().is_empty());
    assert_eq!(backend.remaining(), vec!["trash:///cancelled.txt"]);
}

#[test]
fn every_native_operation_keeps_both_sides_scopes_and_undo_remembers_them() {
    let scratch = Scratch::new("scopes");
    let source = scratch.join("a.txt");
    write(&source, "a");
    let folder = scratch.join("dst");
    fs::create_dir(&folder).unwrap();

    let operations = FileOperations::new();
    let user = Scope::User;
    let admin = Scope::Admin;
    let requests = [
        Request::Trash {
            paths: vec![source.clone()],
            scope: admin,
        },
        Request::Copy {
            paths: vec![source.clone()],
            to: folder.clone(),
            scope: admin,
            target_scope: user,
            helper: false,
        },
        Request::Move {
            paths: vec![source.clone()],
            to: folder.clone(),
            scope: user,
            target_scope: admin,
        },
        Request::Rename {
            path: source.clone(),
            name: "b.txt".to_string(),
            scope: admin,
        },
        Request::NewFolder {
            name: "new".to_string(),
            in_folder: folder.clone(),
            scope: admin,
        },
        Request::DeletePermanent {
            paths: vec![source.clone()],
            scope: admin,
            helper: false,
        },
    ];
    for request in &requests {
        let plan = operations.plan(request);
        assert_eq!(plan.scope(), request.scope());
        assert_eq!(plan.target_scope(), request.target_scope());
        if request.scope() == admin || request.target_scope() == admin {
            assert!(plan.is_admin());
        }
        assert_eq!(
            crate::admin::scoped_uri(&source, request.scope()),
            Some(
                format!(
                    "{}{}",
                    if request.scope() == admin {
                        "admin://"
                    } else {
                        "file://"
                    },
                    "/tmp/"
                ) + crate::admin::scoped_uri(&source, request.scope())
                    .unwrap()
                    .split("/tmp/")
                    .nth(1)
                    .unwrap()
            )
        );
    }

    // The undo stack records the scope of the operation that produced it.
    let mut operations = FileOperations::new();
    operations.push_undo(UndoRecord {
        kind: RecordKind::Rename {
            from: scratch.join("old.txt"),
            to: scratch.join("new.txt"),
        },
        scope: admin,
        target_scope: user,
    });
    let undo = operations.plan(&Request::Undo);
    assert_eq!(undo.scope(), admin);
    assert_eq!(undo.target_scope(), user);
}

/// An administrator location has no trash (GVfs's admin backend reports
/// "Operation not supported"). Undoing an administrator New Folder deletes the
/// still-empty folder; undoing a copy into an administrator folder is refused
/// with a reason instead of deleting what may have been edited since.
#[test]
fn administrator_undo_never_plans_a_trash() {
    let scratch = Scratch::new("admin-undo");
    let folder = scratch.join("New Folder");
    fs::create_dir(&folder).expect("new folder");
    let copy = scratch.join("copy.txt");
    fs::write(&copy, "x").expect("copy");

    let undo_of = |kind: RecordKind, scope: Scope, target_scope: Scope| {
        let mut operations = FileOperations::new();
        operations.push_undo(UndoRecord {
            kind,
            scope,
            target_scope,
        });
        operations.plan(&Request::Undo)
    };
    let new_folder = || RecordKind::NewFolder {
        path: folder.clone(),
    };
    let copied = || RecordKind::Copy {
        copies: vec![copy.clone()],
        replaced: Vec::new(),
    };

    let admin = undo_of(new_folder(), Scope::Admin, Scope::Admin);
    assert_eq!(admin.steps()[0].action, Action::PermanentDelete);
    // Without a GVfs admin mount (as in this test) the emptiness check can't
    // read the folder and refuses it as not empty: the safe default.
    assert_eq!(admin.steps()[0].conflict, Some(Conflict::NotEmpty));
    let user = undo_of(new_folder(), Scope::User, Scope::User);
    assert_eq!(user.steps()[0].action, Action::Trash);

    let admin = undo_of(copied(), Scope::User, Scope::Admin);
    assert_eq!(admin.steps()[0].conflict, Some(Conflict::NoAdminTrash));
    let user = undo_of(copied(), Scope::User, Scope::User);
    assert_eq!(user.steps()[0].conflict, None);
}

#[test]
fn an_archive_changed_after_planning_is_read_again_not_from_the_plan() {
    // The job reuses the index its plan read (one decode of a big tar.xz, not
    // three), but only while the file is the one the plan saw.
    let scratch = Scratch::new("extract-index-cache");
    let source = scratch.join("one");
    fs::create_dir_all(&source).unwrap();
    write(&source.join("a.txt"), "first");
    let archive = make_zip(&scratch.path, "one.zip", std::slice::from_ref(&source));
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let mut operations = FileOperations::new();

    let plan = operations.plan(&extract_request(&archive, &dest));
    assert!(plan.problem().is_none(), "{:?}", plan.problem());

    // Replace the archive between plan and run: different size, so the
    // planned index would point at the wrong bytes.
    write(&source.join("a.txt"), "second, and longer");
    fs::remove_file(&archive).unwrap();
    let rebuilt = make_zip(&scratch.path, "one.zip", std::slice::from_ref(&source));
    assert_eq!(rebuilt, archive);

    let report = operations
        .execute(
            &plan,
            &Decisions::new(Vec::new()),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(read(&dest.join("one/a.txt")), "second, and longer");
}

// ---------------------------------------------------------------------------
// P2bi: passwords reach the worker, and never a request, plan or log
// ---------------------------------------------------------------------------

#[test]
fn a_stored_password_extracts_without_entering_a_request_plan_or_report() {
    let scratch = Scratch::new("p2bi-leak");
    let archive = scratch.join("aes.zip");
    make_aes_zip(&archive, "sentinel-p2bi");
    let out = scratch.join("out");
    fs::create_dir_all(&out).unwrap();
    let store = Arc::new(crate::archive::PasswordStore::new());
    store.insert(&archive, crate::archive::Password::new("sentinel-p2bi"));
    let mut operations = FileOperations::with_password_store(store);

    let request = extract_request(&archive, &out);
    let plan = operations.plan(&request);
    assert!(plan.problem().is_none(), "{:?}", plan.problem());
    assert!(!format!("{request:?}").contains("sentinel-p2bi"));
    assert!(!format!("{plan:?}").contains("sentinel-p2bi"));

    crate::fileops::clear_captured_log();
    let report = operations
        .execute(
            &plan,
            &Decisions::new(Vec::new()),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert_eq!(read(&out.join("secret.txt")), "the aes payload");
    assert_eq!(report.password_need(), None);
    assert!(!format!("{report:?}").contains("sentinel-p2bi"));
    assert!(!report.lines().join(" | ").contains("sentinel-p2bi"));
    assert!(
        !crate::fileops::captured_log()
            .join("\n")
            .contains("sentinel-p2bi")
    );
    assert_eq!(
        format!("{:?}", crate::archive::Password::new("sentinel-p2bi")),
        "Password(…)"
    );
}

#[test]
fn a_window_job_without_a_password_is_refused_before_extracting() {
    let scratch = Scratch::new("p2bi-needed");
    let archive = scratch.join("aes.zip");
    make_aes_zip(&archive, "sentinel-p2bi");
    let out = scratch.join("out");
    fs::create_dir_all(&out).unwrap();
    let operations = FileOperations::new();

    let plan = operations.plan(&extract_request(&archive, &out));
    assert!(plan.password_need().is_some());
    assert!(
        plan.problem()
            .is_some_and(|problem| problem.contains("password-protected")),
        "{:?}",
        plan.problem()
    );
    assert!(plan.steps().is_empty());
    assert!(!out.join("secret.txt").exists());
}

#[test]
fn an_automation_job_never_uses_a_stored_password() {
    let scratch = Scratch::new("p2bi-automation");
    let archive = scratch.join("aes.zip");
    make_aes_zip(&archive, "sentinel-p2bi");
    let out = scratch.join("out");
    fs::create_dir_all(&out).unwrap();
    let store = Arc::new(crate::archive::PasswordStore::new());
    store.insert(&archive, crate::archive::Password::new("sentinel-p2bi"));
    let operations = FileOperations::with_password_store(store);

    let plan = operations.plan_with(&extract_request(&archive, &out), PasswordAccess::Automation);
    let problem = plan.problem().expect("automation is refused");
    assert!(problem.contains("password-protected"), "{problem}");
    assert!(
        problem.contains("Unlock it in the Gimbal window first."),
        "{problem}"
    );
    assert_eq!(plan.password_need(), Some(PasswordProblem::Needed));
    assert!(plan.steps().is_empty());

    // The window's own plan still sees the stored password.
    let window = operations.plan(&extract_request(&archive, &out));
    assert!(window.problem().is_none(), "{:?}", window.problem());
}

// ---------------------------------------------------------------------------
// P2bm: one Trash, on the main drive
// ---------------------------------------------------------------------------

#[test]
fn trashinfo_writes_an_absolute_encoded_path_that_reads_back() {
    use std::os::unix::ffi::OsStrExt;
    let odd = PathBuf::from(std::ffi::OsStr::from_bytes(
        b"/mnt/drive 2/50%/caf\xc3\xa9/\xff.bin",
    ));
    let date = trashinfo::DeletionDate {
        year: 2026,
        month: 12,
        day: 9,
        hour: 13,
        minute: 4,
        second: 5,
    };
    let text = trashinfo::format(&odd, &date);
    assert_eq!(
        text,
        "[Trash Info]\nPath=/mnt/drive%202/50%25/caf%C3%A9/%FF.bin\nDeletionDate=2026-12-09T13:04:05\n"
    );
    let parsed = trashinfo::parse(&text).unwrap();
    assert_eq!(parsed.path, odd);
    assert_eq!(parsed.deletion_date, date);
}

#[test]
fn the_trash_margin_is_a_gib_or_one_percent() {
    const GIB: u64 = 1 << 30;
    assert!(trash_fits(GIB, 2 * GIB, 10 * GIB));
    assert!(!trash_fits(GIB + 1, 2 * GIB, 10 * GIB));
    // 1% of a 1 TB drive is more than 1 GiB.
    let tb = 1_000_000_000_000;
    assert!(!trash_fits(GIB, 2 * GIB + 1, tb));
    assert!(trash_fits(GIB, GIB + tb / 100, tb));
    assert!(!trash_fits(1, 0, 0));
}

const ONE_TRASH_CHILD_ENV: &str = "GIMBAL_P2BM_ONE_TRASH_CHILD";

/// The child gets a scratch home trash under `/tmp` and items under
/// `/dev/shm`, two filesystems, so every delete crosses drives as one on a
/// second drive does. Kyle's real Trash must not change.
#[test]
fn one_trash_across_drives_in_a_scratch_home() {
    let tag = format!("gimbal-p2bm-{}", std::process::id());
    let home = std::env::temp_dir().join(&tag);
    let drive = PathBuf::from("/dev/shm").join(&tag);
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&drive);
    fs::create_dir_all(home.join("data")).unwrap();
    if fs::create_dir_all(&drive).is_err() {
        eprintln!("skipped: /dev/shm isn't writable here");
        let _ = fs::remove_dir_all(&home);
        return;
    }
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (
        fs::metadata(&home).unwrap().dev(),
        fs::metadata(&drive).unwrap().dev(),
    );
    if a == b {
        eprintln!("skipped: /tmp and /dev/shm are one filesystem here");
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&drive);
        return;
    }

    let before = real_trash_entries();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fileops::tests::child_one_trash",
            "--ignored",
            "--nocapture",
        ])
        .env(ONE_TRASH_CHILD_ENV, drive.as_os_str())
        .env("GIO_USE_VFS", "local")
        .env("XDG_DATA_HOME", home.join("data"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&drive);
    assert!(
        output.status.success(),
        "child failed\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert_eq!(before, real_trash_entries(), "Kyle's real Trash changed");
}

fn make_tree(root: &Path) {
    fs::create_dir_all(root.join("sub")).unwrap();
    write(&root.join("a.txt"), "alpha");
    fs::write(root.join("sub/b.bin"), vec![9u8; 70_000]).unwrap();
    symlink(Path::new("a.txt"), &root.join("link"));
}

fn assert_tree(root: &Path) {
    assert_eq!(read(&root.join("a.txt")), "alpha");
    assert_eq!(fs::read(root.join("sub/b.bin")).unwrap(), vec![9u8; 70_000]);
    assert_eq!(
        fs::read_link(root.join("link")).unwrap(),
        Path::new("a.txt")
    );
}

fn names_in(folder: &Path) -> Vec<String> {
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

#[test]
#[ignore]
fn child_one_trash() {
    let Some(drive) = std::env::var_os(ONE_TRASH_CHILD_ENV).map(PathBuf::from) else {
        panic!("this test only runs as a child of its parent");
    };
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("XDG_DATA_HOME is set"));
    let trash = data.join("Trash");
    assert_eq!(home_trash::home_trash(), trash);
    let folder = drive.join("Folder one");
    make_tree(&folder);
    assert_eq!(
        home_trash::route(&folder, Scope::User),
        home_trash::Route::Home
    );
    assert_eq!(
        home_trash::route(&folder, Scope::Admin),
        home_trash::Route::Gio
    );

    // 1. Delete copies it into the home trash and removes it from its drive.
    let mut operations = FileOperations::new();
    let request = Request::Trash {
        paths: vec![folder.clone()],
        scope: Scope::User,
    };
    let plan = operations.plan(&request);
    assert_eq!(plan.trash_room(), None);
    assert_eq!(
        total_bytes(&plan_sizes(&plan, &Decisions::from_plan(&plan))),
        Some(70_010),
        "two files and a link"
    );
    let report = operations
        .execute(
            &plan,
            &Decisions::from_plan(&plan),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert!(!folder.exists());
    assert_tree(&trash.join("files/Folder one"));
    let info = trashinfo::parse(&read(&trash.join("info/Folder one.trashinfo"))).unwrap();
    assert_eq!(info.path, folder, "an absolute Path");

    // 2. Undo copies it back and empties the trash.
    let report = run(
        &mut operations,
        &Request::Undo,
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_tree(&folder);
    assert!(names_in(&trash.join("files")).is_empty());
    assert!(names_in(&trash.join("info")).is_empty());

    // 3. Two items with one name get `name` and `name.2`.
    let other = drive.join("again");
    fs::create_dir_all(&other).unwrap();
    write(&other.join("a.txt"), "second");
    let report = run(
        &mut operations,
        &Request::Trash {
            paths: vec![folder.join("a.txt"), other.join("a.txt")],
            scope: Scope::User,
        },
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(names_in(&trash.join("files")), ["a.txt", "a.txt.2"]);
    assert_eq!(
        names_in(&trash.join("info")),
        ["a.txt.2.trashinfo", "a.txt.trashinfo"]
    );

    // 4. The Trash page's restore copies an item back to its drive.
    let uri = "trash:///a.txt.2";
    let item = trash_item(uri, Some(&other.join("a.txt")), Some(1_700_000_000));
    let test_trash = TestTrash::with(vec![item.clone()]);
    test_trash
        .state
        .lock()
        .unwrap()
        .locals
        .push((uri.to_string(), trash.join("files/a.txt.2")));
    let mut restoring = FileOperations::with_trash_backend(Box::new(test_trash.clone()));
    let restore = Request::Restore {
        items: vec![item.identity().clone()],
    };
    let plan = restoring.plan(&restore);
    let report = restoring
        .execute(
            &plan,
            &Decisions::from_plan(&plan),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert_eq!(
        read(&other.join("a.txt")),
        "second",
        "copied back, not the stand-in's text"
    );
    assert_eq!(names_in(&trash.join("files")), ["a.txt"]);
    assert_eq!(names_in(&trash.join("info")), ["a.txt.trashinfo"]);

    // 5. A cancel before the copy leaves the original and nothing in the trash.
    let cancelled = gio::Cancellable::new();
    cancelled.cancel();
    let mut progress = |_: Progress| {};
    let mut reporter = Reporter {
        progress: &mut progress,
        items_total: 1,
        items_done: 0,
        bytes_done: 0,
        bytes_total: None,
        no_space: false,
        counted: None,
        partial_note: None,
    };
    let stop = home_trash::trash_to_home(&folder, &mut reporter, Some(&cancelled)).unwrap_err();
    assert!(stop.cancelled, "{stop:?}");
    assert!(folder.join("sub/b.bin").is_file());
    assert_eq!(names_in(&trash.join("files")), ["a.txt"]);
    assert_eq!(names_in(&trash.join("info")), ["a.txt.trashinfo"]);

    // 6. A move between drives removes the originals after a checked copy and
    //    puts nothing in the trash.
    let target = data.join("moved");
    fs::create_dir_all(&target).unwrap();
    let report = run(
        &mut operations,
        &Request::Move {
            paths: vec![folder.clone()],
            to: target.clone(),
            scope: Scope::User,
            target_scope: Scope::User,
        },
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert!(!folder.exists());
    assert!(target.join("Folder one/sub/b.bin").is_file());
    assert_eq!(names_in(&trash.join("files")), ["a.txt"]);

    // 7. No room on the main drive: a 10 TiB sparse file is refused, nothing
    //    starts, and the plan says how much is needed.
    let huge = drive.join("huge.img");
    fs::File::create(&huge).unwrap().set_len(10 << 40).unwrap();
    let small = drive.join("small.txt");
    write(&small, "small");
    let request = Request::Trash {
        paths: vec![huge.clone(), small.clone()],
        scope: Scope::User,
    };
    let plan = operations.plan(&request);
    let room = plan.trash_room().expect("no room").clone();
    assert_eq!(room.paths, vec![huge.clone(), small.clone()]);
    assert_eq!(room.needed, (10 << 40) + 5);
    assert!(
        plan.steps()
            .iter()
            .all(|step| step.conflict == Some(Conflict::NoRoomInTrash))
    );
    let report = operations
        .execute(
            &plan,
            &Decisions::from_plan(&plan),
            &gio::Cancellable::new(),
            |_| {},
        )
        .unwrap();
    assert!(!report.all_succeeded());
    assert!(huge.exists() && small.exists());
    assert_eq!(names_in(&trash.join("files")), ["a.txt"]);

    // 8. Delete Permanently, the UI's answer to it, removes a whole folder.
    let gone = drive.join("gone");
    make_tree(&gone);
    let report = run(
        &mut operations,
        &Request::DeletePermanent {
            paths: vec![huge.clone(), gone.clone()],
            scope: Scope::User,
            helper: false,
        },
        &Decisions::new(Vec::new()),
        &gio::Cancellable::new(),
    );
    assert!(report.all_succeeded(), "{:?}", report.lines());
    assert!(!huge.exists() && !gone.exists());
}

// P2bs: the administrator tree routines run the same GIO calls through the
// user's own files here (`Scope::User`); `Scope::Admin` only changes the URI.

fn mode_of(path: &Path) -> u32 {
    std::os::unix::fs::MetadataExt::mode(&fs::symlink_metadata(path).unwrap()) & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Run `body` with a reporter whose last progress is returned.
fn with_reporter<T>(body: impl FnOnce(&mut Reporter<'_>) -> T) -> (T, Option<Progress>) {
    let mut last = None;
    let result = {
        let mut progress = |update: Progress| last = Some(update);
        let mut reporter = Reporter {
            progress: &mut progress,
            items_total: 1,
            items_done: 0,
            bytes_done: 0,
            bytes_total: None,
            no_space: false,
            counted: None,
            partial_note: None,
        };
        body(&mut reporter)
    };
    (result, last)
}

fn p2bs_tree(scratch: &Scratch) -> (PathBuf, PathBuf) {
    let tree = scratch.join("tree");
    fs::create_dir_all(tree.join("a/b")).unwrap();
    write(&tree.join("one.txt"), "1");
    write(&tree.join("a/two.txt"), "2");
    write(&tree.join("a/b/three.txt"), "3");
    let outside = scratch.join("outside.txt");
    write(&outside, "keep");
    symlink(&outside, &tree.join("a/link"));
    (tree, outside)
}

#[test]
fn a_tree_delete_goes_bottom_up_and_never_follows_a_link() {
    let scratch = Scratch::new("p2bt-delete");
    let (tree, outside) = p2bs_tree(&scratch);
    let cancellable = gio::Cancellable::new();
    let (result, last) =
        with_reporter(|reporter| delete_tree_reporting(&tree, reporter, &cancellable));
    assert_eq!(result, Ok(()));
    assert!(!tree.exists());
    assert_eq!(read(&outside), "keep", "the link's target stays");
    // Seven entries: the tree, a, a/b, three files and the link.
    let last = last.unwrap();
    assert_eq!(
        (last.bytes_done, last.bytes_total, last.counted),
        (7, Some(7), None)
    );
}

#[test]
fn a_tree_delete_stops_on_cancel_and_names_a_failure() {
    let scratch = Scratch::new("p2bt-delete-stop");
    let (tree, _) = p2bs_tree(&scratch);
    let cancelled = gio::Cancellable::new();
    cancelled.cancel();
    let (result, _) = with_reporter(|reporter| delete_tree_reporting(&tree, reporter, &cancelled));
    assert_eq!(result, Err("cancelled".to_string()));
    assert!(tree.join("a/b/three.txt").exists());

    set_mode(&tree.join("a/b"), 0o555);
    let cancellable = gio::Cancellable::new();
    let (result, _) =
        with_reporter(|reporter| delete_tree_reporting(&tree, reporter, &cancellable));
    set_mode(&tree.join("a/b"), 0o755);
    let error = result.unwrap_err();
    assert!(
        error.contains(&tree.join("a/b/three.txt").display().to_string()),
        "{error}"
    );
}

/// A fake administrator helper: `script` runs under `sh` after reading
/// each order line it answers.
fn fake_helper(script: &str) -> admin_helper::Session {
    let mut command = std::process::Command::new("sh");
    command.arg("-c").arg(script);
    admin_helper::Session::start_with(command).unwrap()
}

fn run_on(
    session: &mut admin_helper::Session,
    order: &admin_helper::Order,
) -> (Result<(), String>, Option<Progress>) {
    let cancellable = gio::Cancellable::new();
    with_reporter(|reporter| session.run(order, reporter, &cancellable))
}

#[test]
fn the_admin_helpers_lines_drive_the_bar_and_its_answer() {
    let order = admin_helper::Order::Delete(PathBuf::from("/mnt/x"));
    let mut session = fake_helper(
        "read order; echo counting 400; echo progress 10 500; echo progress 500 500; \
         echo finished 500 0 0; \
         read order; echo progress 1 3; echo \"failure couldn't delete /x: Permission denied\"; \
         echo finished 1 2 0; \
         read order; echo \"refused Gimbal won't change /etc as administrator.\"; \
         echo finished 0 0 0; \
         read order; echo finished 3 0 1",
    );
    let (result, last) = run_on(&mut session, &order);
    assert_eq!(result, Ok(()));
    let last = last.unwrap();
    assert_eq!(
        (last.bytes_done, last.bytes_total, last.counted),
        (500, Some(500), None)
    );
    // The same helper answers the job's next orders: one password prompt.
    assert_eq!(
        run_on(&mut session, &order).0,
        Err("couldn't delete /x: Permission denied (and 1 more)".to_string())
    );
    assert_eq!(
        run_on(&mut session, &order).0,
        Err("Gimbal won't change /etc as administrator.".to_string())
    );
    assert_eq!(run_on(&mut session, &order).0, Err("cancelled".to_string()));
}

#[test]
fn a_dismissed_password_prompt_changes_nothing_and_isnt_asked_again() {
    let order = admin_helper::Order::Own(PathBuf::from("/mnt/x"));
    let mut session = fake_helper("exit 126");
    let refused = "the administrator password wasn't given, so nothing was changed".to_string();
    assert_eq!(run_on(&mut session, &order).0, Err(refused.clone()));
    assert_eq!(run_on(&mut session, &order).0, Err(refused));
    let mut broken = fake_helper("read order; echo oops >&2; exit 3");
    assert_eq!(
        run_on(&mut broken, &order).0,
        Err("the administrator helper stopped early: oops".to_string())
    );
}

#[test]
fn take_ownership_as_the_user_only_adds_owner_bits() {
    let scratch = Scratch::new("p2bs-own-user");
    let (tree, _) = p2bs_tree(&scratch);
    set_mode(&tree.join("one.txt"), 0o000);
    let mut operations = FileOperations::new();
    let request = Request::TakeOwnership {
        paths: vec![tree.clone()],
        scope: Scope::User,
    };
    let report = run(
        &mut operations,
        &request,
        &Decisions::default(),
        &gio::Cancellable::new(),
    );
    assert!(
        report
            .items
            .iter()
            .all(|item| item.outcome == ItemOutcome::Done),
        "{:?}",
        report.items
    );
    assert_eq!(mode_of(&tree.join("one.txt")), 0o600);
}

#[test]
fn a_copy_of_an_unreadable_file_names_it() {
    if crate::admin::current_uid() == Ok(0) {
        return;
    }
    let scratch = Scratch::new("p2bs-named");
    let source = scratch.join("src");
    fs::create_dir_all(&source).unwrap();
    write(&source.join("secret.txt"), "x");
    set_mode(&source.join("secret.txt"), 0o000);
    let to = scratch.join("to");
    fs::create_dir_all(&to).unwrap();
    let mut operations = FileOperations::new();
    let request = Request::Copy {
        paths: vec![source.clone()],
        to: to.clone(),
        scope: Scope::User,
        target_scope: Scope::User,
        helper: false,
    };
    let report = run(
        &mut operations,
        &request,
        &Decisions::default(),
        &gio::Cancellable::new(),
    );
    set_mode(&source.join("secret.txt"), 0o600);
    let ItemOutcome::Failed(error) = &report.items[0].outcome else {
        panic!("{:?}", report.items);
    };
    assert!(
        error.starts_with(&format!(
            "couldn't read {}: you aren't allowed to",
            source.join("secret.txt").display()
        )),
        "{error}"
    );
}
