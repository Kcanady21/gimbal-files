// SPDX-License-Identifier: GPL-3.0-or-later
//! Walking and deleting big folders on several threads (P2bt).
//!
//! Kyle, Dec 10: a large file job may use at most half the computer's cores.
//! [`worker_threads`] is that number. [`list_tree`] lists a folder with that
//! many threads, and [`delete_tree`] removes it: every file and link first,
//! then the folders, deepest first, each depth on all threads at once. A link
//! is removed, never followed, and with `one_drive` nothing on another drive
//! (a mount inside the folder) is entered or removed.
//!
//! Copies and moves stay one file at a time: they are limited by the drive,
//! not the processor, and several writers on one drive slow a hard disk or
//! SATA SSD down and would break the per-file resume journal (P2bn).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How often a running walk or delete reports.
pub const REPORT_EVERY: Duration = Duration::from_millis(100);

/// How many failures a [`DeleteOutcome`] keeps word for word.
pub const KEEP_FAILURES: usize = 20;

/// Half the cores, at least one: the most threads a large file job uses.
pub fn worker_threads() -> usize {
    threads_for(std::thread::available_parallelism().map_or(1, |cores| cores.get()))
}

/// [`worker_threads`] for a given core count.
pub fn threads_for(cores: usize) -> usize {
    (cores / 2).max(1)
}

/// A folder's contents, listed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Files, links and anything else that isn't a folder.
    pub files: Vec<PathBuf>,
    /// Folders with their depth below the root (the root is 0).
    pub folders: Vec<(usize, PathBuf)>,
    /// Folders on another drive, not entered.
    pub other_drive: Vec<PathBuf>,
    /// Folders that couldn't be opened, with why.
    pub unreadable: Vec<(PathBuf, String)>,
}

impl Listing {
    pub fn entries(&self) -> u64 {
        (self.files.len() + self.folders.len()) as u64
    }
}

/// What a [`delete_tree`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeleteOutcome {
    pub deleted: u64,
    pub failed: u64,
    /// The first [`KEEP_FAILURES`] failures, as sentences naming the path.
    pub failures: Vec<String>,
    pub cancelled: bool,
}

/// One report from a running [`delete_tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteProgress {
    /// Still listing: this many entries found so far.
    Counting(u64),
    /// Deleting: `deleted` of `total` entries gone.
    Deleting { deleted: u64, total: u64 },
}

/// Something that says whether to stop, from any thread.
pub type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

struct Queue {
    folders: Vec<(usize, PathBuf)>,
    busy: usize,
}

/// List `root` with `threads` threads. `found` counts entries as they are
/// found, for a caller that reports while this runs. A root that isn't a
/// folder (a file or a link) is the only entry. `None` when `stop` said so.
pub fn list_tree(
    root: &Path,
    threads: usize,
    one_drive: bool,
    stop: Stop<'_>,
    found: &AtomicU64,
) -> Option<Listing> {
    let mut listing = Listing::default();
    let Ok(meta) = fs::symlink_metadata(root) else {
        return Some(listing);
    };
    found.fetch_add(1, Ordering::Relaxed);
    if !meta.is_dir() {
        listing.files.push(root.to_path_buf());
        return Some(listing);
    }
    listing.folders.push((0, root.to_path_buf()));
    let drive = meta.dev();
    let queue = Mutex::new(Queue {
        folders: vec![(0, root.to_path_buf())],
        busy: 0,
    });
    let wake = Condvar::new();
    let stopped = AtomicBool::new(false);
    let parts: Vec<Listing> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.max(1))
            .map(|_| {
                scope.spawn(|| {
                    let mut part = Listing::default();
                    loop {
                        let (depth, folder) = {
                            let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if stopped.load(Ordering::Relaxed) {
                                    return part;
                                }
                                if let Some(next) = queue.folders.pop() {
                                    queue.busy += 1;
                                    break next;
                                }
                                if queue.busy == 0 {
                                    wake.notify_all();
                                    return part;
                                }
                                queue = wake.wait(queue).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        if stop() {
                            stopped.store(true, Ordering::Relaxed);
                            wake.notify_all();
                            return part;
                        }
                        let mut found_here = Vec::new();
                        match fs::read_dir(&folder) {
                            Ok(children) => {
                                for child in children {
                                    let child = match child {
                                        Ok(child) => child.path(),
                                        Err(error) => {
                                            part.unreadable
                                                .push((folder.clone(), error.to_string()));
                                            continue;
                                        }
                                    };
                                    found.fetch_add(1, Ordering::Relaxed);
                                    match fs::symlink_metadata(&child) {
                                        Ok(meta) if meta.is_dir() => {
                                            if one_drive && meta.dev() != drive {
                                                part.other_drive.push(child);
                                            } else {
                                                part.folders.push((depth + 1, child.clone()));
                                                found_here.push((depth + 1, child));
                                            }
                                        }
                                        // A file, a link (never followed) or an
                                        // entry gone since it was listed.
                                        _ => part.files.push(child),
                                    }
                                }
                            }
                            Err(error) => part.unreadable.push((folder.clone(), error.to_string())),
                        }
                        let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                        queue.folders.extend(found_here);
                        queue.busy -= 1;
                        wake.notify_all();
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap_or_default())
            .collect()
    });
    if stopped.load(Ordering::Relaxed) {
        return None;
    }
    for part in parts {
        listing.files.extend(part.files);
        listing.folders.extend(part.folders);
        listing.other_drive.extend(part.other_drive);
        listing.unreadable.extend(part.unreadable);
    }
    Some(listing)
}

/// Walk `root` on `threads` threads. `visit` sees each entry with its own
/// metadata (a link is not followed) and returns the children to walk next,
/// so it decides what to enter and may read the folder itself. Each thread
/// keeps its own `A`; all of them come back at the end, in no set order.
/// `stop` is asked before each entry and ends the walk early.
pub fn walk_parallel<A: Default + Send>(
    root: &Path,
    threads: usize,
    stop: Stop<'_>,
    visit: &(dyn Fn(&mut A, &Path, &fs::Metadata) -> Vec<PathBuf> + Sync),
) -> Vec<A> {
    struct Paths {
        waiting: Vec<PathBuf>,
        busy: usize,
        stopped: bool,
    }
    let queue = Mutex::new(Paths {
        waiting: vec![root.to_path_buf()],
        busy: 0,
        stopped: false,
    });
    let wake = Condvar::new();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.max(1))
            .map(|_| {
                scope.spawn(|| {
                    let mut part = A::default();
                    loop {
                        let path = {
                            let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if queue.stopped {
                                    return part;
                                }
                                if let Some(next) = queue.waiting.pop() {
                                    queue.busy += 1;
                                    break next;
                                }
                                if queue.busy == 0 {
                                    wake.notify_all();
                                    return part;
                                }
                                queue = wake.wait(queue).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        let children = if stop() {
                            let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                            queue.stopped = true;
                            wake.notify_all();
                            return part;
                        } else {
                            match fs::symlink_metadata(&path) {
                                Ok(meta) => visit(&mut part, &path, &meta),
                                Err(_) => Vec::new(),
                            }
                        };
                        let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                        queue.waiting.extend(children);
                        queue.busy -= 1;
                        wake.notify_all();
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().ok())
            .collect()
    })
}

/// Delete `root` and everything in it with `threads` threads: files and links
/// first, then folders deepest first. `progress` is called on this thread
/// about every [`REPORT_EVERY`]. Nothing is retried; a failure is named and
/// the rest goes on, so whatever can go does. `stop` is asked between
/// entries; what is gone stays gone.
pub fn delete_tree(
    root: &Path,
    threads: usize,
    one_drive: bool,
    stop: Stop<'_>,
    progress: &mut dyn FnMut(DeleteProgress),
) -> DeleteOutcome {
    let mut outcome = DeleteOutcome::default();
    let threads = threads.max(1);

    // 1. List, reporting the count as it grows.
    let found = AtomicU64::new(0);
    let listing = std::thread::scope(|scope| {
        let walk = scope.spawn(|| list_tree(root, threads, one_drive, stop, &found));
        while !walk.is_finished() {
            std::thread::sleep(REPORT_EVERY);
            progress(DeleteProgress::Counting(found.load(Ordering::Relaxed)));
        }
        walk.join().unwrap_or(None)
    });
    let Some(listing) = listing else {
        outcome.cancelled = true;
        return outcome;
    };
    let failures = Mutex::new(Vec::new());
    let failed = AtomicU64::new(0);
    let fail = |message: String| {
        failed.fetch_add(1, Ordering::Relaxed);
        let mut failures = failures.lock().unwrap_or_else(|e| e.into_inner());
        if failures.len() < KEEP_FAILURES {
            failures.push(message);
        }
    };
    for folder in &listing.other_drive {
        fail(format!(
            "{} is on another drive, so it was left alone",
            folder.display()
        ));
    }
    for (folder, error) in &listing.unreadable {
        fail(format!("couldn't open {}: {error}", folder.display()));
    }

    // 2. Delete: files, then each depth of folders, deepest first.
    let total = listing.entries();
    let deleted = AtomicU64::new(0);
    let cancelled = AtomicBool::new(false);
    let mut folders = listing.folders;
    folders.sort_by_key(|(depth, _)| std::cmp::Reverse(*depth));
    let mut stages: Vec<Vec<&Path>> = vec![listing.files.iter().map(PathBuf::as_path).collect()];
    let mut start = 0;
    while start < folders.len() {
        let depth = folders[start].0;
        let end = folders[start..]
            .iter()
            .position(|(d, _)| *d != depth)
            .map_or(folders.len(), |offset| start + offset);
        stages.push(
            folders[start..end]
                .iter()
                .map(|(_, p)| p.as_path())
                .collect(),
        );
        start = end;
    }
    let remove_folders = AtomicBool::new(false);
    for (index, stage) in stages.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        remove_folders.store(index > 0, Ordering::Relaxed);
        let next = AtomicUsize::new(0);
        let running = AtomicUsize::new(threads);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    loop {
                        if stop() {
                            cancelled.store(true, Ordering::Relaxed);
                            break;
                        }
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = stage.get(at) else {
                            break;
                        };
                        let result = if remove_folders.load(Ordering::Relaxed) {
                            fs::remove_dir(path)
                        } else {
                            fs::remove_file(path)
                        };
                        match result {
                            Ok(()) => {
                                deleted.fetch_add(1, Ordering::Relaxed);
                            }
                            // A folder left non-empty by an earlier failure is
                            // not a second problem worth naming.
                            Err(error)
                                if remove_folders.load(Ordering::Relaxed)
                                    && error.raw_os_error() == Some(39) =>
                            {
                                failed.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(error) => fail(format!(
                                "couldn't delete {}: {}",
                                path.display(),
                                plain_error(&error)
                            )),
                        }
                    }
                    running.fetch_sub(1, Ordering::Relaxed);
                });
            }
            while running.load(Ordering::Relaxed) > 0 {
                std::thread::sleep(REPORT_EVERY.min(Duration::from_millis(20)));
                progress(DeleteProgress::Deleting {
                    deleted: deleted.load(Ordering::Relaxed),
                    total,
                });
            }
        });
    }
    progress(DeleteProgress::Deleting {
        deleted: deleted.load(Ordering::Relaxed),
        total,
    });
    outcome.deleted = deleted.load(Ordering::Relaxed);
    outcome.failed = failed.load(Ordering::Relaxed);
    outcome.failures = failures.into_inner().unwrap_or_else(|e| e.into_inner());
    outcome.cancelled = cancelled.load(Ordering::Relaxed);
    outcome
}

/// "Permission denied" rather than "Permission denied (os error 13)".
fn plain_error(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.find(" (os error ") {
        Some(at) => text[..at].to_string(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "gimbal-p2bt-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0.join("tree/a/b"), fs::Permissions::from_mode(0o755));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// tree/{one.txt, a/{two.txt, link -> ../../outside.txt, b/three.txt}},
    /// plus 200 files in tree/many so the threads share real work.
    fn tree(scratch: &Scratch) -> (PathBuf, PathBuf) {
        let tree = scratch.0.join("tree");
        fs::create_dir_all(tree.join("a/b")).unwrap();
        fs::create_dir_all(tree.join("many")).unwrap();
        fs::write(tree.join("one.txt"), "1").unwrap();
        fs::write(tree.join("a/two.txt"), "2").unwrap();
        fs::write(tree.join("a/b/three.txt"), "3").unwrap();
        for index in 0..200 {
            fs::write(tree.join(format!("many/{index}")), "x").unwrap();
        }
        let outside = scratch.0.join("outside.txt");
        fs::write(&outside, "keep").unwrap();
        symlink(&outside, tree.join("a/link")).unwrap();
        (tree, outside)
    }

    const NEVER: Stop<'static> = &|| false;

    #[test]
    fn half_the_cores_and_never_none() {
        assert_eq!(threads_for(0), 1);
        assert_eq!(threads_for(1), 1);
        assert_eq!(threads_for(2), 1);
        assert_eq!(threads_for(16), 8);
        assert_eq!(threads_for(32), 16);
        assert!(worker_threads() >= 1);
    }

    #[test]
    fn a_listing_is_the_same_on_one_thread_or_many() {
        let scratch = Scratch::new("list");
        let (tree, _) = tree(&scratch);
        let found = AtomicU64::new(0);
        let one = list_tree(&tree, 1, true, NEVER, &found).unwrap();
        assert_eq!(found.load(Ordering::Relaxed), one.entries());
        // tree, a, a/b, many; 3 files, a link and 200 files.
        assert_eq!((one.folders.len(), one.files.len()), (4, 204));
        let many = list_tree(&tree, 8, true, NEVER, &AtomicU64::new(0)).unwrap();
        let sorted = |listing: &Listing| {
            let mut files = listing.files.clone();
            files.sort();
            let mut folders = listing.folders.clone();
            folders.sort();
            (files, folders)
        };
        assert_eq!(sorted(&one), sorted(&many));
        assert!(many.folders.contains(&(2, tree.join("a/b"))));
    }

    #[test]
    fn a_parallel_walk_visits_every_entry_once() {
        let scratch = Scratch::new("walk");
        let (tree, _) = tree(&scratch);
        let parts: Vec<Vec<PathBuf>> = walk_parallel(&tree, 4, NEVER, &|seen, path, meta| {
            seen.push(path.to_path_buf());
            if meta.is_dir() {
                fs::read_dir(path)
                    .map(|children| children.flatten().map(|child| child.path()).collect())
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        });
        let mut seen: Vec<PathBuf> = parts.into_iter().flatten().collect();
        seen.sort();
        let before = seen.len();
        seen.dedup();
        assert_eq!((before, seen.len()), (208, 208));
        let none: Vec<Vec<PathBuf>> = walk_parallel(&tree, 4, &|| true, &|seen, path, _| {
            seen.push(path.to_path_buf());
            Vec::new()
        });
        assert!(none.iter().all(Vec::is_empty));
    }

    #[test]
    fn a_delete_removes_everything_and_never_follows_a_link() {
        let scratch = Scratch::new("delete");
        let (tree, outside) = tree(&scratch);
        let mut reports = Vec::new();
        let outcome = delete_tree(&tree, 4, true, NEVER, &mut |p| reports.push(p));
        assert_eq!(
            outcome,
            DeleteOutcome {
                deleted: 208,
                ..DeleteOutcome::default()
            }
        );
        assert!(!tree.exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(
            reports.last(),
            Some(&DeleteProgress::Deleting {
                deleted: 208,
                total: 208
            })
        );
        // A single file or link is deleted as itself.
        let file = scratch.0.join("lone.txt");
        fs::write(&file, "x").unwrap();
        assert_eq!(delete_tree(&file, 2, true, NEVER, &mut |_| {}).deleted, 1);
        assert!(!file.exists());
    }

    #[test]
    fn a_delete_names_what_it_couldnt_remove_and_keeps_going() {
        let scratch = Scratch::new("delete-fail");
        let (tree, _) = tree(&scratch);
        // a/b can't be changed: three.txt stays, so a/b, a and the tree do.
        fs::set_permissions(tree.join("a/b"), fs::Permissions::from_mode(0o555)).unwrap();
        let outcome = delete_tree(&tree, 3, true, NEVER, &mut |_| {});
        assert!(outcome.failed >= 1);
        assert!(
            outcome.failures[0].contains(&tree.join("a/b/three.txt").display().to_string()),
            "{:?}",
            outcome.failures
        );
        assert!(outcome.failures[0].ends_with("Permission denied"));
        assert!(!tree.join("many").exists(), "everything else went");
        assert!(tree.join("a/b/three.txt").exists());
    }

    #[test]
    fn a_stopped_delete_says_so_and_stops_between_entries() {
        let scratch = Scratch::new("delete-stop");
        let (tree, _) = tree(&scratch);
        let outcome = delete_tree(&tree, 2, true, &|| true, &mut |_| {});
        assert!(outcome.cancelled);
        assert_eq!(outcome.deleted, 0);
        assert!(tree.join("a/b/three.txt").exists());
    }
}
