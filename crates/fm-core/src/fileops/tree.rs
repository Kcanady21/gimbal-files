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
//! The administrator helper runs these as root in folders the user can change
//! at any moment. So each job holds the item open and reaches everything in it
//! from there ([`Top`]), never through a link: with a folder swapped for a
//! link between the listing and the work, the work fails there instead of
//! happening somewhere else.
//!
//! Copies and moves stay one file at a time: they are limited by the drive,
//! not the processor, and several writers on one drive slow a hard disk or
//! SATA SSD down and would break the per-file resume journal (P2bn).

use std::ffi::OsStr;
use std::fs;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Gid, Mode, OFlags, ResolveFlags, Stat, Uid, chownat, fstat,
    mkdirat, openat, openat2, readlinkat, statat, symlinkat, unlinkat,
};
use rustix::io::Errno;

/// How often a running walk or delete reports.
pub const REPORT_EVERY: Duration = Duration::from_millis(100);

/// How much of one file a copy moves between progress reports.
const COPY_PIECE: u64 = 64 << 20;

/// How many failures a [`TreeOutcome`] keeps word for word.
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

/// What a [`delete_tree`], [`own_tree`] or [`copy_tree_owned`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TreeOutcome {
    /// Entries deleted or changed, or bytes copied.
    pub done: u64,
    pub failed: u64,
    /// The first [`KEEP_FAILURES`] failures, as sentences naming the path.
    pub failures: Vec<String>,
    pub cancelled: bool,
}

/// One report from a running tree job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeProgress {
    /// Still listing: this many entries found so far.
    Counting(u64),
    /// Working: `done` of `total` (entries, or bytes for a copy).
    Working { done: u64, total: u64 },
}

/// Something that says whether to stop, from any thread.
pub type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

struct Queue {
    folders: Vec<(usize, PathBuf)>,
    busy: usize,
}

/// `path` with every link resolved except the item itself: what the jobs here
/// must be given. They never follow a link, so one that takes a folder's place
/// afterwards stops them instead of leading them somewhere else.
pub fn resolve_item(path: &Path) -> std::io::Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => Ok(fs::canonicalize(folder)?.join(name)),
        _ => fs::canonicalize(path),
    }
}

/// The item a job works on, held open. Everything in it is reached from here,
/// through folders only: a folder that was swapped for a link since it was
/// listed can't lead the job (which may run as root) out of the item.
struct Top<'a> {
    root: &'a Path,
    /// The folder the item is in.
    outside: OwnedFd,
    /// The item itself, when it's a folder.
    inside: Option<OwnedFd>,
    drive: u64,
    one_drive: bool,
}

const FOLDER: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// Only a place to act from: it needs no permission to read the folder.
const PLACE: OFlags = FOLDER.union(OFlags::PATH);

impl<'a> Top<'a> {
    /// Open `root`, whose path must be resolved ([`resolve_item`]).
    fn open(root: &'a Path, one_drive: bool) -> std::io::Result<Self> {
        let (Some(folder), Some(name)) = (root.parent(), root.file_name()) else {
            return Err(std::io::ErrorKind::InvalidInput.into());
        };
        let outside = open_beneath(CWD, folder, PLACE, ResolveFlags::NO_SYMLINKS)?;
        let found = statat(&outside, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let inside = match FileType::from_raw_mode(found.st_mode) {
            FileType::Directory => Some(openat(&outside, name, PLACE, Mode::empty())?),
            _ => None,
        };
        let drive = match &inside {
            Some(inside) => fstat(inside)?.st_dev,
            None => found.st_dev,
        };
        Ok(Self {
            root,
            outside,
            inside,
            drive,
            one_drive,
        })
    }

    /// Open a folder of the item (or the item) by its full path.
    fn folder(&self, path: &Path, flags: OFlags) -> std::io::Result<OwnedFd> {
        let below = path
            .strip_prefix(self.root)
            .map_err(|_| std::io::ErrorKind::InvalidInput)?;
        let inside = self
            .inside
            .as_ref()
            .ok_or(std::io::ErrorKind::NotADirectory)?;
        let mut resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
        if self.one_drive {
            resolve |= ResolveFlags::NO_XDEV;
        }
        let below = match below.as_os_str().is_empty() {
            true => Path::new("."),
            false => below,
        };
        open_beneath(inside, below, flags, resolve)
    }

    /// The folder that holds the entry `path` of the item, or the item itself.
    fn holder(&self, folder: &Path) -> std::io::Result<OwnedFd> {
        if Some(folder) == self.root.parent() {
            return self.outside.try_clone();
        }
        self.folder(folder, PLACE)
    }
}

fn open_beneath(
    from: impl AsFd,
    path: &Path,
    flags: OFlags,
    resolve: ResolveFlags,
) -> std::io::Result<OwnedFd> {
    openat2(from, path, flags, Mode::empty(), resolve).map_err(|error| match error {
        // It was a folder when it was listed: a link on the way there (LOOP),
        // in its place (NOTDIR), or another drive (XDEV).
        Errno::LOOP | Errno::NOTDIR | Errno::XDEV => {
            std::io::Error::other("it was replaced meanwhile")
        }
        error => error.into(),
    })
}

/// List `root` (a resolved path, [`resolve_item`]) with `threads` threads.
/// `found` counts entries as they are found, for a caller that reports while
/// this runs. A root that isn't a folder (a file or a link) is the only entry.
/// `None` when `stop` said so.
pub fn list_tree(
    root: &Path,
    threads: usize,
    one_drive: bool,
    stop: Stop<'_>,
    found: &AtomicU64,
) -> Option<Listing> {
    match Top::open(root, one_drive) {
        Ok(top) => list_top(&top, threads, stop, found),
        Err(error) => {
            let mut listing = Listing::default();
            if error.kind() != std::io::ErrorKind::NotFound {
                listing
                    .unreadable
                    .push((root.to_path_buf(), plain_error(&error)));
            }
            Some(listing)
        }
    }
}

fn list_top(top: &Top<'_>, threads: usize, stop: Stop<'_>, found: &AtomicU64) -> Option<Listing> {
    let mut listing = Listing::default();
    found.fetch_add(1, Ordering::Relaxed);
    if top.inside.is_none() {
        listing.files.push(top.root.to_path_buf());
        return Some(listing);
    }
    listing.folders.push((0, top.root.to_path_buf()));
    let queue = Mutex::new(Queue {
        folders: vec![(0, top.root.to_path_buf())],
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
                        if let Err(error) =
                            list_folder(top, depth, &folder, &mut part, &mut found_here, found)
                        {
                            part.unreadable.push((folder, plain_error(&error)));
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

/// Add what is in `folder` to `part`, and its folders to `inside` too.
fn list_folder(
    top: &Top<'_>,
    depth: usize,
    folder: &Path,
    part: &mut Listing,
    inside: &mut Vec<(usize, PathBuf)>,
    found: &AtomicU64,
) -> std::io::Result<()> {
    let open = top.folder(folder, FOLDER)?;
    for entry in Dir::read_from(&open)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        found.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(name);
        let is_folder = matches!(entry.file_type(), FileType::Directory | FileType::Unknown);
        // A file, a link (never followed) or an entry gone since it was
        // listed needs no closer look.
        let metadata = is_folder
            .then(|| statat(&open, name, AtFlags::SYMLINK_NOFOLLOW).ok())
            .flatten()
            .filter(|found| FileType::from_raw_mode(found.st_mode) == FileType::Directory);
        match metadata {
            Some(found) if top.one_drive && found.st_dev != top.drive => {
                part.other_drive.push(path);
            }
            Some(_) => {
                part.folders.push((depth + 1, path.clone()));
                inside.push((depth + 1, path));
            }
            None => part.files.push(path),
        }
    }
    Ok(())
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

/// Entries of one folder, a share of the work for one thread.
struct Share<'a> {
    folder: &'a Path,
    names: Vec<&'a OsStr>,
}

/// The most entries of one folder a thread takes at a time.
const SHARE: usize = 128;

/// Split `entries` into shares, keeping their order. A listing has the entries
/// of one folder together, so most of them need no folder opened.
fn shares<'a>(entries: impl Iterator<Item = &'a Path>) -> Vec<Share<'a>> {
    let mut shares: Vec<Share<'a>> = Vec::new();
    for entry in entries {
        let (Some(folder), Some(name)) = (entry.parent(), entry.file_name()) else {
            continue;
        };
        match shares.last_mut() {
            Some(share) if share.folder == folder && share.names.len() < SHARE => {
                share.names.push(name);
            }
            _ => shares.push(Share {
                folder,
                names: vec![name],
            }),
        }
    }
    shares
}

/// One job over the entries of an item, on several threads.
struct Work<'a> {
    top: &'a Top<'a>,
    threads: usize,
    stop: Stop<'a>,
    done: AtomicU64,
    cancelled: AtomicBool,
    failures: Failures,
}

/// What a job does to one entry: the open folder it's in, its name there, and
/// its path for a message. `Err(None)` is a failure that needs no words.
type Act<'a> = &'a (dyn Fn(&OwnedFd, &OsStr, &Path) -> Result<(), Option<String>> + Sync);

impl<'a> Work<'a> {
    fn new(top: &'a Top<'a>, threads: usize, stop: Stop<'a>, listing: &Listing) -> Self {
        let failures = Failures::default();
        failures.add_listing(listing);
        Self {
            top,
            threads,
            stop,
            done: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            failures,
        }
    }

    /// Do `act` to every entry. `tick` is called on this thread meanwhile.
    fn run<'e>(
        &self,
        entries: impl Iterator<Item = &'e Path>,
        act: Act<'_>,
        tick: &mut dyn FnMut(u64),
    ) {
        let shares = shares(entries);
        let next = AtomicUsize::new(0);
        let running = AtomicUsize::new(self.threads);
        std::thread::scope(|scope| {
            for _ in 0..self.threads {
                scope.spawn(|| {
                    while let Some(share) = shares.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if !self.run_share(share, act) {
                            break;
                        }
                    }
                    running.fetch_sub(1, Ordering::Relaxed);
                });
            }
            while running.load(Ordering::Relaxed) > 0 {
                std::thread::sleep(Duration::from_millis(20));
                tick(self.done.load(Ordering::Relaxed));
            }
        });
    }

    /// `false` when the job was stopped.
    fn run_share(&self, share: &Share<'_>, act: Act<'_>) -> bool {
        let folder = match self.top.holder(share.folder) {
            Ok(folder) => folder,
            Err(error) => {
                self.failures.add(format!(
                    "couldn't open {}: {}",
                    share.folder.display(),
                    plain_error(&error)
                ));
                self.failures.count_more(share.names.len() as u64 - 1);
                return true;
            }
        };
        for name in &share.names {
            if (self.stop)() || self.cancelled.load(Ordering::Relaxed) {
                self.cancelled.store(true, Ordering::Relaxed);
                return false;
            }
            match act(&folder, name, &share.folder.join(name)) {
                Ok(()) => {
                    self.done.fetch_add(1, Ordering::Relaxed);
                }
                Err(Some(message)) => self.failures.add(message),
                Err(None) => self.failures.count_more(1),
            }
        }
        true
    }

    fn into_outcome(self) -> TreeOutcome {
        let done = self.done.load(Ordering::Relaxed);
        let cancelled = self.cancelled.load(Ordering::Relaxed);
        self.failures.into_outcome(done, cancelled)
    }
}

/// Open `root` and list it on `threads` threads while reporting the count.
/// `Err` holds the outcome of a job that ends there.
fn begin<'a>(
    root: &'a Path,
    threads: usize,
    one_drive: bool,
    stop: Stop<'_>,
    progress: &mut dyn FnMut(TreeProgress),
) -> Result<(Top<'a>, Listing), TreeOutcome> {
    let failures = Failures::default();
    let top = match Top::open(root, one_drive) {
        Ok(top) => top,
        Err(error) => {
            failures.add(format!(
                "couldn't open {}: {}",
                root.display(),
                plain_error(&error)
            ));
            return Err(failures.into_outcome(0, false));
        }
    };
    let found = AtomicU64::new(0);
    let listing = std::thread::scope(|scope| {
        let walk = scope.spawn(|| list_top(&top, threads, stop, &found));
        while !walk.is_finished() {
            std::thread::sleep(REPORT_EVERY.min(Duration::from_millis(20)));
            progress(TreeProgress::Counting(found.load(Ordering::Relaxed)));
        }
        walk.join().unwrap_or(None)
    });
    match listing {
        Some(listing) => Ok((top, listing)),
        None => Err(failures.into_outcome(0, true)),
    }
}

/// Delete `root` (a resolved path, [`resolve_item`]) and everything in it with
/// `threads` threads: files and links first, then folders deepest first.
/// `progress` is called on this thread while it runs. Nothing is retried; a
/// failure is named and the rest goes on, so whatever can go does. `stop` is
/// asked between entries; what is gone stays gone.
pub fn delete_tree(
    root: &Path,
    threads: usize,
    one_drive: bool,
    stop: Stop<'_>,
    progress: &mut dyn FnMut(TreeProgress),
) -> TreeOutcome {
    let threads = threads.max(1);
    let (top, listing) = match begin(root, threads, one_drive, stop, progress) {
        Ok(begun) => begun,
        Err(outcome) => return outcome,
    };
    let work = Work::new(&top, threads, stop, &listing);
    let total = listing.entries();
    let mut tick = |done| progress(TreeProgress::Working { done, total });
    let delete = |flags: AtFlags| {
        move |folder: &OwnedFd, name: &OsStr, path: &Path| {
            unlinkat(folder, name, flags).map_err(|error| {
                // A folder left non-empty by an earlier failure is not a
                // second problem worth naming.
                (error != Errno::NOTEMPTY).then(|| {
                    format!(
                        "couldn't delete {}: {}",
                        path.display(),
                        plain_error(&error.into())
                    )
                })
            })
        }
    };
    work.run(
        listing.files.iter().map(PathBuf::as_path),
        &delete(AtFlags::empty()),
        &mut tick,
    );
    // Then each depth of folders, deepest first.
    let mut folders = listing.folders;
    folders.sort_by_key(|(depth, _)| std::cmp::Reverse(*depth));
    for level in folders.chunk_by(|(one, _), (other, _)| one == other) {
        if work.cancelled.load(Ordering::Relaxed) {
            break;
        }
        work.run(
            level.iter().map(|(_, path)| path.as_path()),
            &delete(AtFlags::REMOVEDIR),
            &mut tick,
        );
    }
    let outcome = work.into_outcome();
    tick(outcome.done);
    outcome
}

/// Collects failures from any thread: a count, and the first
/// [`KEEP_FAILURES`] word for word.
#[derive(Default)]
struct Failures {
    count: AtomicU64,
    kept: Mutex<Vec<String>>,
}

impl Failures {
    fn add(&self, message: String) {
        self.count.fetch_add(1, Ordering::Relaxed);
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() < KEEP_FAILURES {
            kept.push(message);
        }
    }

    /// Failures there is nothing more to say about.
    fn count_more(&self, count: u64) {
        self.count.fetch_add(count, Ordering::Relaxed);
    }

    fn add_listing(&self, listing: &Listing) {
        for folder in &listing.other_drive {
            self.add(format!(
                "{} is on another drive, so it was left alone",
                folder.display()
            ));
        }
        for (folder, error) in &listing.unreadable {
            self.add(format!("couldn't open {}: {error}", folder.display()));
        }
    }

    fn into_outcome(self, done: u64, cancelled: bool) -> TreeOutcome {
        TreeOutcome {
            done,
            failed: self.count.load(Ordering::Relaxed),
            failures: self.kept.into_inner().unwrap_or_else(|e| e.into_inner()),
            cancelled,
        }
    }
}

/// Make Mine (P2bt): give every entry of `root` (a resolved path,
/// [`resolve_item`]) to `uid`:`gid` and add the owner's read and write (and
/// search on folders) to its mode, on `threads` threads. A link's own owner
/// changes; its target never does. With `one_drive`, nothing on another drive
/// is entered or changed.
pub fn own_tree(
    root: &Path,
    uid: u32,
    gid: u32,
    threads: usize,
    one_drive: bool,
    stop: Stop<'_>,
    progress: &mut dyn FnMut(TreeProgress),
) -> TreeOutcome {
    let threads = threads.max(1);
    let (top, listing) = match begin(root, threads, one_drive, stop, progress) {
        Ok(begun) => begun,
        Err(outcome) => return outcome,
    };
    let work = Work::new(&top, threads, stop, &listing);
    let total = listing.entries();
    let mut tick = |done| progress(TreeProgress::Working { done, total });
    let entries = listing.folders.iter().map(|(_, path)| path.as_path());
    let entries = entries.chain(listing.files.iter().map(PathBuf::as_path));
    let own = |folder: &OwnedFd, name: &OsStr, path: &Path| {
        own_one(folder, name, uid, gid).map_err(|error| {
            Some(format!(
                "couldn't change the owner of {}: {}",
                path.display(),
                plain_error(&error)
            ))
        })
    };
    work.run(entries, &own, &mut tick);
    let outcome = work.into_outcome();
    tick(outcome.done);
    outcome
}

fn own_one(folder: &OwnedFd, name: &OsStr, uid: u32, gid: u32) -> std::io::Result<()> {
    // The entry itself, whatever it is, and the same one for both steps.
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let entry = openat(folder, name, flags, Mode::empty())?;
    give(&entry, uid, gid)?;
    let found = fstat(&entry)?;
    let kind = FileType::from_raw_mode(found.st_mode);
    if kind == FileType::Symlink {
        return Ok(());
    }
    let mode = found.st_mode & 0o7777;
    let wanted = super::access::with_owner_bits(mode, kind == FileType::Directory);
    if wanted != mode {
        // The kernel changes no mode through a place-only descriptor, but
        // this name leads to exactly the file it holds.
        let held = format!("/proc/self/fd/{}", entry.as_raw_fd());
        fs::set_permissions(held, fs::Permissions::from_mode(wanted))?;
    }
    Ok(())
}

/// Change the owner of what `entry` holds, a link itself included.
fn give(entry: &OwnedFd, uid: u32, gid: u32) -> std::io::Result<()> {
    let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(gid));
    Ok(chownat(
        entry,
        "",
        Some(uid),
        Some(gid),
        AtFlags::EMPTY_PATH,
    )?)
}

/// Copy as Administrator (P2bt): copy `source` to `target` (which must not
/// exist yet) as this process, then give every copy to `uid`:`gid` with the
/// owner's read and write added, keeping the other mode bits and the
/// modification times. Both are resolved paths ([`resolve_item`]), and the
/// target's folder must belong to `uid`. Links are copied as links. Devices,
/// pipes and sockets are left out and named. One file at a time: a copy is
/// limited by the drive, not the processor. `done` counts bytes. On stop, the
/// half-written file is removed; what was copied before stays.
pub fn copy_tree_owned(
    source: &Path,
    target: &Path,
    uid: u32,
    gid: u32,
    stop: Stop<'_>,
    progress: &mut dyn FnMut(TreeProgress),
) -> TreeOutcome {
    let failures = Failures::default();
    let (from, listing) = match begin(source, worker_threads(), false, stop, progress) {
        Ok(begun) => begun,
        Err(outcome) => return outcome,
    };
    let mut to = match Target::open(target, uid) {
        Ok(to) => to,
        Err(why) => {
            failures.add(why);
            return failures.into_outcome(0, false);
        }
    };
    failures.add_listing(&listing);
    let total: u64 = listing
        .files
        .iter()
        .filter_map(|path| fs::symlink_metadata(path).ok())
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
        .sum();
    let mut copied = 0u64;
    let mut last_report = std::time::Instant::now();
    let mut report = |copied: u64, force: bool, progress: &mut dyn FnMut(TreeProgress)| {
        if force || last_report.elapsed() >= REPORT_EVERY {
            last_report = std::time::Instant::now();
            progress(TreeProgress::Working {
                done: copied,
                total,
            });
        }
    };

    // Folders first, shallowest first, so every file has somewhere to go.
    let mut folders = listing.folders.clone();
    folders.sort_by_key(|(depth, _)| *depth);
    let mut made = Vec::new();
    for (_, folder) in &folders {
        if stop() {
            return failures.into_outcome(copied, true);
        }
        let below = folder.strip_prefix(source).unwrap_or(Path::new(""));
        match to.make_folder(below) {
            Ok(()) => made.push((folder, below)),
            Err(error) => failures.add(format!(
                "couldn't create {}: {}",
                target.join(below).display(),
                plain_error(&error)
            )),
        }
    }

    for share in shares(listing.files.iter().map(PathBuf::as_path)) {
        let below = share.folder.strip_prefix(source).ok();
        let open = from
            .holder(share.folder)
            .and_then(|reading| Ok((reading, to.holder(below)?)));
        let (reading, writing) = match open {
            Ok(open) => open,
            Err(error) => {
                failures.add(format!(
                    "couldn't open {}: {}",
                    share.folder.display(),
                    plain_error(&error)
                ));
                failures.count_more(share.names.len() as u64 - 1);
                continue;
            }
        };
        for name in &share.names {
            if stop() {
                return failures.into_outcome(copied, true);
            }
            // The item itself gets the target's name.
            let new_name = match below {
                Some(_) => name,
                None => to.name,
            };
            let copy = CopyOne {
                reading: &reading,
                name,
                writing: &writing,
                new_name,
                uid,
                gid,
            };
            match copy.run(stop, &mut |bytes| {
                copied += bytes;
                report(copied, false, progress);
            }) {
                Ok(()) => {}
                Err(CopyFailure::Stopped) => return failures.into_outcome(copied, true),
                Err(CopyFailure::Special) => failures.add(format!(
                    "{} is a device, pipe or socket, so it wasn't copied",
                    share.folder.join(name).display()
                )),
                Err(CopyFailure::Failed(error)) => failures.add(format!(
                    "couldn't copy {}: {}",
                    share.folder.join(name).display(),
                    plain_error(&error)
                )),
            }
        }
    }

    // Folder owners, modes and times last, deepest first, so filling a
    // folder doesn't change its time again.
    for (folder, below) in made.iter().rev() {
        let finished = from
            .folder(folder, PLACE)
            .and_then(|folder| Ok(fstat(&folder)?))
            .and_then(|found| to.finish_folder(below, &found, uid, gid));
        if let Err(error) = finished {
            failures.add(format!(
                "couldn't finish {}: {}",
                target.join(below).display(),
                plain_error(&error)
            ));
        }
    }
    report(copied, true, progress);
    failures.into_outcome(copied, false)
}

/// The new item a copy makes, held open like a [`Top`].
struct Target<'a> {
    /// The user's folder it goes into.
    outside: OwnedFd,
    name: &'a OsStr,
    /// The copy itself, once its folder is made.
    inside: Option<OwnedFd>,
}

impl<'a> Target<'a> {
    fn open(target: &'a Path, uid: u32) -> Result<Self, String> {
        let shown = target.display();
        let (Some(folder), Some(name)) = (target.parent(), target.file_name()) else {
            return Err(format!("{shown} has no folder"));
        };
        let open = open_beneath(CWD, folder, PLACE, ResolveFlags::NO_SYMLINKS)
            .and_then(|outside| Ok((fstat(&outside)?, outside)));
        let (found, outside) =
            open.map_err(|error| format!("couldn't open {}: {error}", folder.display()))?;
        if found.st_uid != uid {
            return Err(format!("{} isn't yours", folder.display()));
        }
        if statat(&outside, name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            return Err(format!("{shown} already exists"));
        }
        Ok(Self {
            outside,
            name,
            inside: None,
        })
    }

    /// The folder `below` the copy, or `None` for the one the copy goes into.
    fn holder(&self, below: Option<&Path>) -> std::io::Result<OwnedFd> {
        let Some(below) = below else {
            return self.outside.try_clone();
        };
        let inside = self.inside.as_ref().ok_or(std::io::ErrorKind::NotFound)?;
        if below.as_os_str().is_empty() {
            return inside.try_clone();
        }
        let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
        open_beneath(inside, below, PLACE, resolve)
    }

    fn make_folder(&mut self, below: &Path) -> std::io::Result<()> {
        let mode = Mode::from_raw_mode(0o755);
        let Some(name) = below.file_name() else {
            mkdirat(&self.outside, self.name, mode)?;
            self.inside = Some(openat(&self.outside, self.name, PLACE, Mode::empty())?);
            return Ok(());
        };
        let folder = self.holder(below.parent())?;
        Ok(mkdirat(&folder, name, mode)?)
    }

    fn finish_folder(&self, below: &Path, found: &Stat, uid: u32, gid: u32) -> std::io::Result<()> {
        let place = self.holder(Some(below))?;
        let folder = fs::File::from(openat(&place, ".", FOLDER, Mode::empty())?);
        std::os::unix::fs::fchown(&folder, Some(uid), Some(gid))?;
        folder.set_permissions(fs::Permissions::from_mode(super::access::with_owner_bits(
            found.st_mode & 0o7777,
            true,
        )))?;
        match modified(found) {
            Some(time) => folder.set_times(fs::FileTimes::new().set_modified(time)),
            None => Ok(()),
        }
    }
}

fn modified(found: &Stat) -> Option<SystemTime> {
    let nanos = Duration::from_nanos(found.st_mtime_nsec);
    let seconds = Duration::from_secs(found.st_mtime.unsigned_abs());
    match found.st_mtime < 0 {
        true => UNIX_EPOCH.checked_sub(seconds)?.checked_add(nanos),
        false => UNIX_EPOCH.checked_add(seconds)?.checked_add(nanos),
    }
}

enum CopyFailure {
    /// `stop` said so part-way.
    Stopped,
    Special,
    Failed(std::io::Error),
}

impl<E: Into<std::io::Error>> From<E> for CopyFailure {
    fn from(error: E) -> Self {
        CopyFailure::Failed(error.into())
    }
}

/// One file or link to copy, from an open folder to a new name in another.
struct CopyOne<'a> {
    reading: &'a OwnedFd,
    name: &'a OsStr,
    writing: &'a OwnedFd,
    new_name: &'a OsStr,
    uid: u32,
    gid: u32,
}

impl CopyOne<'_> {
    fn run(&self, stop: Stop<'_>, copied: &mut dyn FnMut(u64)) -> Result<(), CopyFailure> {
        let found = statat(self.reading, self.name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(found.st_mode) {
            FileType::Symlink => {
                let link = readlinkat(self.reading, self.name, Vec::new())?;
                symlinkat(&link, self.writing, self.new_name)?;
                let owner = (Uid::from_raw(self.uid), Gid::from_raw(self.gid));
                Ok(chownat(
                    self.writing,
                    self.new_name,
                    Some(owner.0),
                    Some(owner.1),
                    AtFlags::SYMLINK_NOFOLLOW,
                )?)
            }
            FileType::RegularFile => {
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                let mode = Mode::from_raw_mode(0o600);
                let output = fs::File::from(openat(self.writing, self.new_name, flags, mode)?);
                let result = self.file(output, stop, copied);
                if result.is_err() {
                    let _ = unlinkat(self.writing, self.new_name, AtFlags::empty());
                }
                result
            }
            _ => Err(CopyFailure::Special),
        }
    }

    /// Copy one regular file to the new `output`, then give it to the user with
    /// the owner bits added and the source's modification time.
    fn file(
        &self,
        mut output: fs::File,
        stop: Stop<'_>,
        copied: &mut dyn FnMut(u64),
    ) -> Result<(), CopyFailure> {
        use std::io::Read;
        // NONBLOCK, so a pipe that took its place can't hold the job up.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let input = fs::File::from(openat(self.reading, self.name, flags, Mode::empty())?);
        let meta = input.metadata()?;
        if !meta.is_file() {
            return Err(CopyFailure::Special);
        }
        // `io::copy` between files uses the kernel's copy (`copy_file_range`,
        // which btrfs and XFS can turn into a shared-extent clone), in pieces so
        // a big file still moves the bar and can stop part-way.
        loop {
            if stop() {
                return Err(CopyFailure::Stopped);
            }
            let piece = std::io::copy(&mut (&input).take(COPY_PIECE), &mut output)?;
            if piece == 0 {
                break;
            }
            copied(piece);
        }
        std::os::unix::fs::fchown(&output, Some(self.uid), Some(self.gid))?;
        output.set_permissions(fs::Permissions::from_mode(super::access::with_owner_bits(
            meta.mode() & 0o7777,
            false,
        )))?;
        if let Ok(time) = meta.modified() {
            output.set_times(fs::FileTimes::new().set_modified(time))?;
        }
        // No fsync per file: Files flushes the whole drive once per copied item
        // (P2bn's `durable::flush`), which is far faster for many small files.
        Ok(())
    }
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
    use std::os::unix::fs::symlink;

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
            TreeOutcome {
                done: 208,
                ..TreeOutcome::default()
            }
        );
        assert!(!tree.exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(
            reports.last(),
            Some(&TreeProgress::Working {
                done: 208,
                total: 208
            })
        );
        // A single file or link is deleted as itself.
        let file = scratch.0.join("lone.txt");
        fs::write(&file, "x").unwrap();
        assert_eq!(delete_tree(&file, 2, true, NEVER, &mut |_| {}).done, 1);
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

    /// This test process's user and group, as a new file gets them.
    fn me() -> (u32, u32) {
        let meta = fs::metadata("/proc/self").unwrap();
        (meta.uid(), meta.gid())
    }

    #[test]
    fn make_mine_adds_owner_bits_everywhere_and_leaves_link_targets() {
        let scratch = Scratch::new("own");
        let (tree, outside) = tree(&scratch);
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(tree.join("a/two.txt"), fs::Permissions::from_mode(0o044)).unwrap();
        fs::set_permissions(tree.join("a/b"), fs::Permissions::from_mode(0o055)).unwrap();
        let (uid, gid) = me();
        // a/b can't be listed by the walk (this test isn't root), so its
        // file stays as it is and is named.
        let outcome = own_tree(&tree, uid, gid, 4, true, NEVER, &mut |_| {});
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().mode() & 0o7777;
        assert_eq!(mode(&tree.join("a/two.txt")), 0o644);
        assert_eq!(mode(&tree.join("a/b")), 0o755);
        assert_eq!(mode(&outside), 0o400, "the link's target is never changed");
        assert_eq!(outcome.failed, 1, "{:?}", outcome.failures);
        assert!(outcome.failures[0].starts_with("couldn't open"));
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        let again = own_tree(&tree, uid, gid, 4, true, NEVER, &mut |_| {});
        assert_eq!((again.failed, again.done), (0, 208));
    }

    #[test]
    fn copy_as_admin_copies_everything_as_the_user_with_times_and_links() {
        let scratch = Scratch::new("copy");
        let (tree, outside) = tree(&scratch);
        fs::write(tree.join("big.bin"), vec![7u8; 9 << 20]).unwrap();
        fs::set_permissions(tree.join("a/two.txt"), fs::Permissions::from_mode(0o440)).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(tree.join("one.txt"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
        let (uid, gid) = me();
        let target = scratch.0.join("copy");
        let mut reports = Vec::new();
        let outcome = copy_tree_owned(&tree, &target, uid, gid, NEVER, &mut |p| reports.push(p));
        assert_eq!(outcome.failed, 0, "{:?}", outcome.failures);
        let bytes = (9 << 20) + 3 + 200;
        assert_eq!(outcome.done, bytes);
        assert_eq!(
            reports.last(),
            Some(&TreeProgress::Working {
                done: bytes,
                total: bytes
            })
        );
        assert_eq!(fs::read(target.join("big.bin")).unwrap().len(), 9 << 20);
        assert_eq!(
            fs::read_to_string(target.join("a/b/three.txt")).unwrap(),
            "3"
        );
        assert_eq!(fs::read_link(target.join("a/link")).unwrap(), outside);
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().mode() & 0o7777;
        assert_eq!(mode(&target.join("a/two.txt")), 0o640, "owner bits added");
        assert_eq!(
            fs::metadata(target.join("one.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
        assert!(tree.join("a/two.txt").exists(), "the original stays");

        // An existing target is refused; a stopped copy says so.
        let again = copy_tree_owned(&tree, &target, uid, gid, NEVER, &mut |_| {});
        assert_eq!(again.failed, 1);
        assert!(again.failures[0].ends_with("already exists"));
        let stopped = copy_tree_owned(
            &tree,
            &scratch.0.join("copy2"),
            uid,
            gid,
            &|| true,
            &mut |_| {},
        );
        assert!(stopped.cancelled);
    }

    /// `picked/{sub/notes.txt, 300 fillers}` and `outside/notes.txt`, a private
    /// file. The folder `sub` is swapped for a link to `outside` as soon as the
    /// job has listed both folders.
    fn swapped(scratch: &Scratch, job: &dyn Fn(&Path, Stop<'_>) -> TreeOutcome) -> TreeOutcome {
        let (picked, outside) = (scratch.0.join("picked"), scratch.0.join("outside"));
        fs::create_dir_all(picked.join("sub")).unwrap();
        fs::create_dir(&outside).unwrap();
        for n in 0..300 {
            fs::write(picked.join(format!("filler{n}")), "x").unwrap();
        }
        fs::write(picked.join("sub/notes.txt"), "picked").unwrap();
        fs::write(outside.join("notes.txt"), "outside").unwrap();
        fs::set_permissions(outside.join("notes.txt"), fs::Permissions::from_mode(0o400)).unwrap();
        let (asked, away) = (AtomicU64::new(0), scratch.0.join("moved-away"));
        // `stop` is asked once for each folder listed, then for each entry.
        let outcome = job(&picked, &|| {
            if asked.fetch_add(1, Ordering::SeqCst) == 2 {
                fs::rename(picked.join("sub"), &away).unwrap();
                symlink(&outside, picked.join("sub")).unwrap();
            }
            false
        });
        assert!(away.is_dir(), "the swap was made");
        let kept = outside.join("notes.txt");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "outside");
        assert_eq!(fs::metadata(&kept).unwrap().mode() & 0o777, 0o400);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        outcome
    }

    #[test]
    fn a_folder_swapped_for_a_link_never_leads_a_job_outside() {
        let (uid, gid) = me();
        // With one thread the folder is always reached after the swap; with
        // more it may be open already, and is then still the picked one.
        let named = |threads: usize, outcome: &TreeOutcome| {
            let words = outcome.failures.join("\n");
            let replaced = words.contains("it was replaced meanwhile");
            assert!(replaced || threads > 1, "{words}");
        };
        for threads in [1, 4] {
            let scratch = Scratch::new("swap-delete");
            let outcome = swapped(&scratch, &|picked, stop| {
                delete_tree(picked, threads, true, stop, &mut |_| {})
            });
            named(threads, &outcome);
            let scratch = Scratch::new("swap-own");
            let outcome = swapped(&scratch, &|picked, stop| {
                own_tree(picked, uid, gid, threads, true, stop, &mut |_| {})
            });
            named(threads, &outcome);
        }
        // A copy as administrator could have read a private file.
        let scratch = Scratch::new("swap-copy");
        let target = scratch.0.join("copy");
        swapped(&scratch, &|picked, stop| {
            copy_tree_owned(picked, &target, uid, gid, stop, &mut |_| {})
        });
        if let Ok(copied) = fs::read_to_string(target.join("sub/notes.txt")) {
            assert_eq!(copied, "picked");
        }
        assert!(target.join("filler299").is_file(), "the rest was copied");
    }

    /// The folders a copy makes are in the user's own folder, so they can be
    /// swapped too.
    #[test]
    fn a_new_folder_swapped_for_a_link_never_leads_a_copy_outside() {
        let (uid, gid) = me();
        let scratch = Scratch::new("swap-target");
        let (tree, _) = tree(&scratch);
        let (outside, target) = (scratch.0.join("outside"), scratch.0.join("copy"));
        fs::create_dir(&outside).unwrap();
        let swapped = AtomicBool::new(false);
        let outcome = copy_tree_owned(
            &tree,
            &target,
            uid,
            gid,
            &|| {
                let made = target.join("a/b");
                if made.is_dir() && !swapped.swap(true, Ordering::SeqCst) {
                    fs::rename(target.join("a"), scratch.0.join("moved-away")).unwrap();
                    symlink(&outside, target.join("a")).unwrap();
                }
                false
            },
            &mut |_| {},
        );
        assert!(swapped.load(Ordering::SeqCst));
        assert!(outcome.failed > 0);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert!(target.join("one.txt").is_file(), "the rest was copied");
    }

    /// A link on the way is resolved before a job begins; one that appears
    /// afterwards stops it.
    #[test]
    fn a_job_starts_only_from_a_resolved_path() {
        let scratch = Scratch::new("resolved");
        let (tree, outside) = tree(&scratch);
        symlink(&tree, scratch.0.join("way")).unwrap();
        let through = scratch.0.join("way/a");
        assert_eq!(resolve_item(&through).unwrap(), tree.join("a"));
        assert_eq!(
            resolve_item(&tree.join("a/link")).unwrap(),
            tree.join("a/link"),
            "the item itself may be a link"
        );
        let outcome = delete_tree(&through, 1, true, NEVER, &mut |_| {});
        assert_eq!((outcome.done, outcome.failed), (0, 1));
        assert!(tree.join("a/two.txt").exists() && outside.exists());
    }

    #[test]
    fn a_stopped_delete_says_so_and_stops_between_entries() {
        let scratch = Scratch::new("delete-stop");
        let (tree, _) = tree(&scratch);
        let outcome = delete_tree(&tree, 2, true, &|| true, &mut |_| {});
        assert!(outcome.cancelled);
        assert_eq!(outcome.done, 0);
        assert!(tree.join("a/b/three.txt").exists());
    }
}
