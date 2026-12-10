// SPDX-License-Identifier: GPL-3.0-or-later
//! Files the user can't read or remove (P2bs; Kyle's Dec 10 delete of a
//! 275 GB backup that copied 199 GB into the Trash before "Permission denied").
//!
//! [`check`] walks a planned copy, move, delete or permanent delete before it
//! starts and reports what would stop it, so a job that can never succeed
//! doesn't write anything. [`Blocked::choices`] says what the window may offer
//! instead (take ownership, copy as administrator, delete as administrator,
//! skip those). [`admin_refusal`] is the guard rail for the administrator
//! choices. Everything here reads; nothing changes a file.
//!
//! The check uses each entry's mode, owner and group against the process's
//! uid and groups (`/proc/self/status`), with no new dependency. ACLs, read-only
//! mounts and the sticky bit are not modelled: the real call still reports
//! those, by name ([`denied_message`]).

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use gio::prelude::*;

use super::{Action, Plan, Request, home_trash};
use crate::admin::Scope;

/// Read, write and search bits, as in a mode's `rwx` triplet.
pub const READ: u32 = 4;
pub const WRITE: u32 = 2;
pub const SEARCH: u32 = 1;

/// How many example paths a report keeps.
pub const FIRST_PATHS: usize = 5;

/// A job this big is checked before it starts and stopped if it can't
/// finish; a smaller one runs and reports per item (P2bs).
pub const BLOCK_BYTES: u64 = 1 << 30;
pub const BLOCK_FILES: u64 = 1_000;

/// The process's user and groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ids {
    pub uid: u32,
    pub gids: Vec<u32>,
}

impl Ids {
    /// The running process's ids, from `/proc/self/status`.
    pub fn current() -> Option<Ids> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        Self::from_status(&status)
    }

    /// Parse `Uid:`, `Gid:` and `Groups:` lines (the effective ids).
    pub fn from_status(status: &str) -> Option<Ids> {
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(|rest| {
                    rest.split_whitespace()
                        .filter_map(|word| word.parse::<u32>().ok())
                        .collect::<Vec<u32>>()
                })
        };
        let uid = *field("Uid:")?.get(1)?;
        let gid = *field("Gid:")?.get(1)?;
        let mut gids = vec![gid];
        for group in field("Groups:").unwrap_or_default() {
            if !gids.contains(&group) {
                gids.push(group);
            }
        }
        Some(Ids { uid, gids })
    }
}

/// Whether `ids` has every bit of `want` on an entry with this mode, owner
/// and group. The owner triplet applies to the owner alone, the group one to
/// group members, the other one to everyone else; root may do anything.
pub fn may(mode: u32, owner: u32, group: u32, ids: &Ids, want: u32) -> bool {
    if ids.uid == 0 {
        return true;
    }
    let bits = if owner == ids.uid {
        mode >> 6
    } else if ids.gids.contains(&group) {
        mode >> 3
    } else {
        mode
    } & 7;
    bits & want == want
}

/// What a job needs from an item's tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// A copy: every file readable, every folder listable.
    Read,
    /// A permanent delete: every folder listable and writable, the item's
    /// own folder writable.
    Remove,
    /// A copy that removes the original afterwards: a move or a delete to the
    /// Trash on another drive.
    ReadAndRemove,
}

impl Need {
    fn reads(self) -> bool {
        matches!(self, Need::Read | Need::ReadAndRemove)
    }
    fn removes(self) -> bool {
        matches!(self, Need::Remove | Need::ReadAndRemove)
    }
}

/// Why one entry would stop the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// A file that can't be read.
    CantRead,
    /// A folder that can't be listed or entered.
    CantOpen,
    /// A folder whose contents can't be removed.
    CantRemove,
    /// The folder the item sits in can't be changed, so the item itself
    /// can't be taken out of it.
    ParentLocked,
}

/// One selected item's tree, walked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemAccess {
    pub path: PathBuf,
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
    /// Entries that would stop the job.
    pub problems: u64,
    /// The first [`FIRST_PATHS`] of them.
    pub first: Vec<(PathBuf, Problem)>,
    /// The owners of the entries in `problems`.
    pub owners: BTreeSet<u32>,
    /// The item's own folder can't be changed.
    pub parent_locked: bool,
    /// The owner of that folder, when it is locked.
    pub parent_owner: Option<u32>,
    /// Entries owned by someone else, whether or not they are a problem:
    /// what Make Mine would change.
    pub others_own: u64,
}

impl ItemAccess {
    pub fn blocked(&self) -> bool {
        self.problems > 0 || self.parent_locked
    }
}

/// One thread's share of a [`check_item`] walk.
#[derive(Default)]
struct Part {
    files: u64,
    folders: u64,
    bytes: u64,
    problems: u64,
    first: Vec<(PathBuf, Problem)>,
    owners: BTreeSet<u32>,
    others_own: u64,
}

/// Walk one item for `need` on half the cores (P2bt). Links are never
/// followed (a link is copied as a link); `cancelled` is asked between
/// entries. Up to [`FIRST_PATHS`] example problems are kept, sorted by path.
pub fn check_item(
    path: &Path,
    need: Need,
    ids: &Ids,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> ItemAccess {
    let mut access = ItemAccess {
        path: path.to_path_buf(),
        files: 0,
        folders: 0,
        bytes: 0,
        problems: 0,
        first: Vec::new(),
        owners: BTreeSet::new(),
        parent_locked: false,
        parent_owner: None,
        others_own: 0,
    };
    if need.removes()
        && let Some(parent) = path.parent()
        && let Ok(meta) = fs::metadata(parent)
        && !may(meta.mode(), meta.uid(), meta.gid(), ids, WRITE | SEARCH)
    {
        access.parent_locked = true;
        access.parent_owner = Some(meta.uid());
    }
    let parts = super::tree::walk_parallel::<Part>(
        path,
        super::tree::worker_threads(),
        cancelled,
        &|part, entry, meta| {
            if meta.uid() != ids.uid {
                part.others_own += 1;
            }
            let note = |part: &mut Part, problem: Problem| {
                part.problems += 1;
                part.owners.insert(meta.uid());
                if part.first.len() < FIRST_PATHS {
                    part.first.push((entry.to_path_buf(), problem));
                }
            };
            let file_type = meta.file_type();
            if file_type.is_dir() {
                part.folders += 1;
                if !may(meta.mode(), meta.uid(), meta.gid(), ids, READ | SEARCH) {
                    note(part, Problem::CantOpen);
                    return Vec::new();
                }
                let Ok(children) = fs::read_dir(entry) else {
                    note(part, Problem::CantOpen);
                    return Vec::new();
                };
                let children: Vec<PathBuf> = children.flatten().map(|child| child.path()).collect();
                if need.removes()
                    && !children.is_empty()
                    && !may(meta.mode(), meta.uid(), meta.gid(), ids, WRITE | SEARCH)
                {
                    note(part, Problem::CantRemove);
                }
                children
            } else {
                part.files += 1;
                part.bytes = part.bytes.saturating_add(meta.len());
                if need.reads()
                    && file_type.is_file()
                    && !may(meta.mode(), meta.uid(), meta.gid(), ids, READ)
                {
                    note(part, Problem::CantRead);
                }
                Vec::new()
            }
        },
    );
    for part in parts {
        access.files += part.files;
        access.folders += part.folders;
        access.bytes = access.bytes.saturating_add(part.bytes);
        access.problems += part.problems;
        access.first.extend(part.first);
        access.owners.extend(part.owners);
        access.others_own += part.others_own;
    }
    access.first.sort_by(|a, b| a.0.cmp(&b.0));
    access.first.truncate(FIRST_PATHS);
    access
}

/// The kind of job a report is about, for the dialog's wording and choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Copy,
    Move,
    /// Delete: to the Trash.
    Trash,
    DeletePermanent,
}

/// A job that can't finish as asked, and what is in its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    pub kind: JobKind,
    pub request: Request,
    /// The selected items with a problem.
    pub items: Vec<ItemAccess>,
    /// The selected items without one (what Skip Those keeps).
    pub clean: Vec<PathBuf>,
    pub uid: u32,
    /// Some blocked item is on a drive that keeps no Unix owners (FAT, exFAT,
    /// NTFS): ownership there comes from how it is mounted.
    pub no_owners: bool,
    /// Some blocked item may not be changed as administrator.
    pub refused: Option<String>,
    /// Totals over every checked item, for Delete as Administrator's
    /// confirmation. `partial` when some folder couldn't be opened, so there
    /// is more than this.
    pub bytes: u64,
    pub files: u64,
    pub folders: u64,
    pub partial: bool,
}

/// What the window may offer for a [`Blocked`] job, in button order after
/// Cancel and Show File.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Every problem entry is the user's own: add the owner bits, no password.
    LetMeOpen,
    /// Take ownership as administrator, then run the job.
    MakeMine,
    /// Read the originals as administrator; the copies are the user's.
    CopyAsAdmin,
    /// A move whose item can't leave its folder: copy it instead.
    CopyInstead,
    /// Delete permanently as administrator.
    DeleteAsAdmin,
    /// Run the job for the items without a problem.
    SkipThose,
}

impl Blocked {
    pub fn problems(&self) -> u64 {
        self.items.iter().map(|item| item.problems).sum()
    }

    /// Every owner of a problem entry, the locked folders' owners included.
    pub fn owners(&self) -> BTreeSet<u32> {
        let mut owners = BTreeSet::new();
        for item in &self.items {
            owners.extend(item.owners.iter().copied());
            owners.extend(item.parent_owner);
        }
        owners
    }

    pub fn first_path(&self) -> Option<&Path> {
        self.items
            .iter()
            .find_map(|item| item.first.first().map(|(path, _)| path.as_path()))
            .or_else(|| {
                self.items
                    .iter()
                    .find(|item| item.parent_locked)
                    .map(|item| item.path.as_path())
            })
    }

    pub fn blocked_paths(&self) -> Vec<PathBuf> {
        self.items.iter().map(|item| item.path.clone()).collect()
    }

    /// The choices, pure on the report (tested).
    pub fn choices(&self) -> Vec<Choice> {
        let mut choices = Vec::new();
        let any_parent_locked = self.items.iter().any(|item| item.parent_locked);
        let only_own = self.owners().iter().all(|owner| *owner == self.uid);
        let admin_ok = self.refused.is_none() && !self.no_owners;
        if only_own && !any_parent_locked {
            choices.push(Choice::LetMeOpen);
        } else {
            match self.kind {
                JobKind::Copy => {
                    if self.refused.is_none() {
                        choices.push(Choice::CopyAsAdmin);
                    }
                }
                JobKind::Move => {
                    if any_parent_locked {
                        choices.push(Choice::CopyInstead);
                    } else if admin_ok {
                        choices.push(Choice::MakeMine);
                    }
                }
                JobKind::Trash => {
                    if admin_ok && !any_parent_locked {
                        choices.push(Choice::MakeMine);
                    }
                    if self.refused.is_none() {
                        choices.push(Choice::DeleteAsAdmin);
                    }
                }
                JobKind::DeletePermanent => {
                    if self.refused.is_none() {
                        choices.push(Choice::DeleteAsAdmin);
                    }
                }
            }
        }
        if !self.clean.is_empty() {
            choices.push(Choice::SkipThose);
        }
        choices
    }
}

/// Whether a job is big enough to stop before it starts.
pub fn worth_blocking(bytes: u64, files: u64) -> bool {
    bytes > BLOCK_BYTES || files > BLOCK_FILES
}

/// The need for one planned step, or `None` when the step isn't checked (a
/// move or delete that is a rename on one drive, an administrator job).
pub fn need_for(
    action: Action,
    source: &Path,
    target_folder: Option<&Path>,
    same_device: &dyn Fn(&Path, &Path) -> bool,
    home_trash: &Path,
) -> Option<Need> {
    match action {
        Action::Copy => Some(Need::Read),
        Action::Move => match target_folder {
            Some(folder) if same_device(source, folder) => None,
            _ => Some(Need::ReadAndRemove),
        },
        // P2bm: a delete on the main drive is a rename into its Trash; from
        // another drive it is a copy there and a checked removal.
        Action::Trash => (!same_device(source, home_trash)).then_some(Need::ReadAndRemove),
        Action::PermanentDelete => Some(Need::Remove),
        _ => None,
    }
}

/// Check a planned job before it starts. `None` when it isn't a kind that is
/// checked, nothing is in the way, or it is small enough to just run.
pub fn check(plan: &Plan, cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Blocked> {
    if plan.scope != Scope::User || plan.target_scope != Scope::User {
        return None;
    }
    let kind = match plan.request() {
        Request::Copy { .. } => JobKind::Copy,
        Request::Move { .. } => JobKind::Move,
        Request::Trash { .. } => JobKind::Trash,
        Request::DeletePermanent { .. } => JobKind::DeletePermanent,
        _ => return None,
    };
    let ids = Ids::current()?;
    if ids.uid == 0 {
        return None;
    }
    let device = |path: &Path| home_trash::device_near(path);
    let same_device = |source: &Path, folder: &Path| {
        fs::symlink_metadata(source).ok().map(|meta| meta.dev()) == device(folder)
    };
    let home_trash = home_trash::home_trash();
    let mut items = Vec::new();
    let mut clean = Vec::new();
    let (mut bytes, mut files, mut entries, mut folders) = (0u64, 0u64, 0u64, 0u64);
    let mut partial = false;
    for step in plan.steps() {
        let Some(source) = step.source.as_deref() else {
            continue;
        };
        let folder = step.target.as_deref().and_then(Path::parent);
        let Some(need) = need_for(step.action, source, folder, &same_device, &home_trash) else {
            clean.push(source.to_path_buf());
            continue;
        };
        let access = check_item(source, need, &ids, cancelled);
        bytes = bytes.saturating_add(access.bytes);
        files = files.saturating_add(access.files);
        folders = folders.saturating_add(access.folders);
        entries = entries.saturating_add(access.files + access.folders);
        partial |= access
            .first
            .iter()
            .any(|(_, problem)| *problem == Problem::CantOpen);
        if access.blocked() {
            items.push(access);
        } else {
            clean.push(source.to_path_buf());
        }
        if cancelled() {
            return None;
        }
    }
    let problems: u64 = items.iter().map(|item| item.problems).sum();
    super::log_event(&format!(
        "access check: {} item(s), {entries} entries, {bytes} bytes, {problems} problem(s) in {} item(s)",
        items.len() + clean.len(),
        items.len()
    ));
    if items.is_empty() || !worth_blocking(bytes, entries) {
        return None;
    }
    let no_owners = items.iter().any(|item| !keeps_owners(&item.path));
    let refused = admin_refusals(&items.iter().map(|i| i.path.clone()).collect::<Vec<_>>());
    Some(Blocked {
        kind,
        request: plan.request().clone(),
        items,
        clean,
        uid: ids.uid,
        no_owners,
        refused,
        bytes,
        files,
        folders,
        partial,
    })
}

/// Whether a path's drive keeps Unix owners. FAT, exFAT and NTFS (and FUSE
/// mounts of them) don't: their owner comes from how they are mounted.
pub fn keeps_owners(path: &Path) -> bool {
    let kind = gio::File::for_path(path)
        .query_filesystem_info("filesystem::type", gio::Cancellable::NONE)
        .ok()
        .and_then(|info| info.attribute_string("filesystem::type"))
        .map(|kind| kind.to_string())
        .unwrap_or_default();
    filesystem_keeps_owners(&kind)
}

/// Pure on the filesystem type GIO reports.
pub fn filesystem_keeps_owners(kind: &str) -> bool {
    !matches!(
        kind,
        "vfat" | "msdos" | "fat" | "exfat" | "ntfs" | "ntfs3" | "fuseblk"
    )
}

/// A user's name from `/etc/passwd`, or `None`.
pub fn user_name(uid: u32) -> Option<String> {
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    passwd_name(&passwd, uid)
}

pub fn passwd_name(passwd: &str, uid: u32) -> Option<String> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        (fields.next()?.parse::<u32>().ok()? == uid).then(|| name.to_string())
    })
}

/// "root", or "another user (uid 1001)" when the name isn't known.
pub fn owner_words(uid: u32) -> String {
    user_name(uid).unwrap_or_else(|| format!("another user (uid {uid})"))
}

/// The plain-words failure for a refused read or write of `path`, replacing
/// GIO's or the kernel's "Permission denied (os error 13)" (P2bs).
pub fn denied_message(path: &Path, reading: bool, owner: Option<String>) -> String {
    let verb = if reading { "read" } else { "change" };
    match owner {
        Some(owner) => format!(
            "couldn't {verb} {}: you aren't allowed to (it belongs to {owner})",
            path.display()
        ),
        None => format!("couldn't {verb} {}: you aren't allowed to", path.display()),
    }
}

/// [`denied_message`] when `error` is a permission refusal; `error` as it is
/// otherwise. The owner is looked up from the path itself.
pub fn name_denied(path: &Path, reading: bool, error: &str) -> String {
    let lower = error.to_lowercase();
    if !(lower.contains("permission denied") || lower.contains("os error 13")) {
        return error.to_string();
    }
    let owner = fs::symlink_metadata(path)
        .ok()
        .filter(|meta| crate::admin::current_uid().is_ok_and(|uid| uid != meta.uid()))
        .map(|meta| owner_words(meta.uid()));
    denied_message(path, reading, owner)
}

/// The system folders no administrator choice may change or delete, nor
/// anything inside them.
pub const SYSTEM_FOLDERS: &[&str] = &["/nix", "/etc", "/usr", "/boot", "/var", "/root"];

/// Why `path` may not be deleted or taken over as administrator, or `None`.
/// Pure on the facts given; `path` should be resolved (no symlinks).
pub fn admin_refusal(path: &Path, home: &Path, mount_roots: &[PathBuf]) -> Option<String> {
    let refuse = || {
        Some(format!(
            "Gimbal won't change {} as administrator.",
            path.display()
        ))
    };
    if path == Path::new("/") || path.parent().is_none() {
        return refuse();
    }
    if SYSTEM_FOLDERS.iter().any(|folder| path.starts_with(folder)) {
        return refuse();
    }
    // `/home`, the home folder and anything that contains it.
    if path == Path::new("/home") || home.starts_with(path) {
        return refuse();
    }
    if mount_roots.iter().any(|root| root == path) {
        return refuse();
    }
    None
}

/// The mount points in `/proc/self/mountinfo` (field 5, with `\040`-style
/// escapes decoded).
pub fn mount_roots() -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(|field| PathBuf::from(unescape_mount(field)))
        .collect()
}

fn unescape_mount(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..index + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = (bytes[index + 1] - b'0') as u32 * 64
                + (bytes[index + 2] - b'0') as u32 * 8
                + (bytes[index + 3] - b'0') as u32;
            out.push(value as u8);
            index += 4;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The first refusal among `paths`, each resolved first (a link into a
/// system folder is refused like the folder).
pub fn admin_refusals(paths: &[PathBuf]) -> Option<String> {
    let home = glib::home_dir();
    let home = fs::canonicalize(&home).unwrap_or(home);
    let roots = mount_roots();
    paths.iter().find_map(|path| {
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        admin_refusal(&resolved, &home, &roots)
    })
}

/// Owner read and write, and owner search on folders, added to `mode`;
/// every other bit kept.
pub fn with_owner_bits(mode: u32, is_dir: bool) -> u32 {
    let add = if is_dir { 0o700 } else { 0o600 };
    (mode & 0o7777) | add
}

/// Add the owner bits to every entry of the user's own tree at `path`,
/// top-down so folders open before their children are visited. Links are
/// left alone. Returns how many entries changed.
pub fn add_owner_bits(path: &Path) -> Result<u64, String> {
    let mut changed = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(entry) = stack.pop() {
        let meta = fs::symlink_metadata(&entry).map_err(|error| error.to_string())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.mode() & 0o7777;
        let wanted = with_owner_bits(mode, meta.is_dir());
        if wanted != mode {
            fs::set_permissions(&entry, fs::Permissions::from_mode(wanted))
                .map_err(|error| name_denied(&entry, false, &error.to_string()))?;
            changed += 1;
        }
        if meta.is_dir() {
            for child in fs::read_dir(&entry)
                .map_err(|error| error.to_string())?
                .flatten()
            {
                stack.push(child.path());
            }
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Ids {
        Ids {
            uid: 1000,
            gids: vec![100, 27],
        }
    }

    #[test]
    fn may_reads_the_right_triplet() {
        let me = ids();
        assert!(may(0o600, 1000, 0, &me, READ | WRITE));
        assert!(!may(0o600, 0, 0, &me, READ));
        assert!(may(0o640, 0, 100, &me, READ));
        assert!(!may(0o640, 0, 100, &me, WRITE));
        assert!(may(0o755, 0, 0, &me, READ | SEARCH));
        assert!(!may(0o755, 0, 0, &me, WRITE));
        // The owner triplet alone applies to the owner, even if others may.
        assert!(!may(0o077, 1000, 100, &me, READ));
        let root = Ids {
            uid: 0,
            gids: vec![0],
        };
        assert!(may(0o000, 1000, 1000, &root, READ | WRITE));
    }

    #[test]
    fn ids_come_from_proc_status() {
        let status = "Name:\tx\nUid:\t1000\t1001\t1000\t1000\nGid:\t100\t101\t100\t100\nGroups:\t1 27 101 \n";
        assert_eq!(
            Ids::from_status(status),
            Some(Ids {
                uid: 1001,
                gids: vec![101, 1, 27],
            })
        );
        assert_eq!(Ids::from_status("Name:\tx\n"), None);
    }

    #[test]
    fn the_threshold_is_a_gibibyte_or_a_thousand_entries() {
        assert!(!worth_blocking(BLOCK_BYTES, BLOCK_FILES));
        assert!(worth_blocking(BLOCK_BYTES + 1, 0));
        assert!(worth_blocking(0, BLOCK_FILES + 1));
    }

    #[test]
    fn needs_follow_the_job_and_the_drives() {
        let trash = Path::new("/home/k/.local/share/Trash");
        let same = |_: &Path, _: &Path| true;
        let other = |_: &Path, _: &Path| false;
        let source = Path::new("/mnt/x/a");
        assert_eq!(
            need_for(Action::Copy, source, None, &same, trash),
            Some(Need::Read)
        );
        assert_eq!(
            need_for(
                Action::Move,
                source,
                Some(Path::new("/mnt/x")),
                &same,
                trash
            ),
            None
        );
        assert_eq!(
            need_for(
                Action::Move,
                source,
                Some(Path::new("/home")),
                &other,
                trash
            ),
            Some(Need::ReadAndRemove)
        );
        assert_eq!(need_for(Action::Trash, source, None, &same, trash), None);
        assert_eq!(
            need_for(Action::Trash, source, None, &other, trash),
            Some(Need::ReadAndRemove)
        );
        assert_eq!(
            need_for(Action::PermanentDelete, source, None, &same, trash),
            Some(Need::Remove)
        );
        assert_eq!(need_for(Action::Rename, source, None, &same, trash), None);
    }

    fn item(path: &str, owners: &[u32], parent_owner: Option<u32>) -> ItemAccess {
        ItemAccess {
            path: PathBuf::from(path),
            files: 10,
            folders: 1,
            bytes: 0,
            problems: owners.len() as u64,
            first: owners
                .iter()
                .map(|_| (PathBuf::from(format!("{path}/x")), Problem::CantRead))
                .collect(),
            owners: owners.iter().copied().collect(),
            parent_locked: parent_owner.is_some(),
            parent_owner,
            others_own: 0,
        }
    }

    fn blocked(kind: JobKind, items: Vec<ItemAccess>, clean: &[&str]) -> Blocked {
        Blocked {
            kind,
            request: Request::Trash {
                paths: Vec::new(),
                scope: Scope::User,
            },
            items,
            clean: clean.iter().map(PathBuf::from).collect(),
            uid: 1000,
            no_owners: false,
            refused: None,
            bytes: 0,
            files: 0,
            folders: 0,
            partial: false,
        }
    }

    #[test]
    fn choices_follow_the_job_and_the_owners() {
        let root = || vec![item("/mnt/w/a", &[0], None)];
        assert_eq!(
            blocked(JobKind::Copy, root(), &[]).choices(),
            [Choice::CopyAsAdmin]
        );
        assert_eq!(
            blocked(JobKind::Move, root(), &[]).choices(),
            [Choice::MakeMine]
        );
        // Make Mine is listed before Delete as Administrator: it can be undone
        // from the Trash.
        assert_eq!(
            blocked(JobKind::Trash, root(), &[]).choices(),
            [Choice::MakeMine, Choice::DeleteAsAdmin]
        );
        assert_eq!(
            blocked(JobKind::DeletePermanent, root(), &[]).choices(),
            [Choice::DeleteAsAdmin]
        );
        // A move out of a locked folder: copy instead.
        assert_eq!(
            blocked(JobKind::Move, vec![item("/r/a", &[], Some(0))], &[]).choices(),
            [Choice::CopyInstead]
        );
        // A delete out of a locked folder can't go to the Trash.
        assert_eq!(
            blocked(JobKind::Trash, vec![item("/r/a", &[], Some(0))], &[]).choices(),
            [Choice::DeleteAsAdmin]
        );
        // Only the user's own entries: no password needed.
        assert_eq!(
            blocked(JobKind::Trash, vec![item("/h/a", &[1000], None)], &["/h/b"]).choices(),
            [Choice::LetMeOpen, Choice::SkipThose]
        );
        // No Unix owners on the drive: no Make Mine.
        let mut fat = blocked(JobKind::Trash, root(), &[]);
        fat.no_owners = true;
        assert_eq!(fat.choices(), [Choice::DeleteAsAdmin]);
        // A guard-rail path: nothing as administrator.
        let mut system = blocked(JobKind::Trash, root(), &["/mnt/w/b"]);
        system.refused = Some("no".to_string());
        assert_eq!(system.choices(), [Choice::SkipThose]);
        let mut copy = blocked(JobKind::Copy, root(), &[]);
        copy.refused = Some("no".to_string());
        assert_eq!(copy.choices(), Vec::<Choice>::new());
    }

    #[test]
    fn guard_rails_refuse_system_folders_home_and_mount_roots() {
        let home = Path::new("/home/kyle");
        let roots = vec![
            PathBuf::from("/"),
            PathBuf::from("/mnt/WD-Blue-SSD"),
            PathBuf::from("/run/media/kyle/Nvme-Storage-1"),
        ];
        for refused in [
            "/",
            "/nix",
            "/nix/store/abc",
            "/etc",
            "/etc/passwd",
            "/usr/bin",
            "/boot",
            "/var/lib/x",
            "/root/a",
            "/home",
            "/home/kyle",
            "/mnt/WD-Blue-SSD",
            "/run/media/kyle/Nvme-Storage-1",
        ] {
            assert!(
                admin_refusal(Path::new(refused), home, &roots).is_some(),
                "{refused}"
            );
        }
        for allowed in [
            "/home/kyle/Documents/a",
            "/mnt/WD-Blue-SSD/01.) Cosmic OS Backup",
            "/run/media/kyle/Nvme-Storage-1/x",
            "/tmp/gimbal-x",
            "/etcetera",
        ] {
            assert!(
                admin_refusal(Path::new(allowed), home, &roots).is_none(),
                "{allowed}"
            );
        }
    }

    #[test]
    fn a_link_into_a_system_folder_is_refused_like_the_folder() {
        let scratch = std::env::temp_dir().join(format!("gimbal-p2bs-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).unwrap();
        let link = scratch.join("etc-link");
        std::os::unix::fs::symlink("/etc", &link).unwrap();
        assert!(admin_refusals(std::slice::from_ref(&link)).is_some());
        assert!(admin_refusals(std::slice::from_ref(&scratch)).is_none());
        fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn mount_fields_are_unescaped() {
        assert_eq!(unescape_mount("/mnt/a\\040b"), "/mnt/a b");
        assert_eq!(unescape_mount("/plain"), "/plain");
    }

    #[test]
    fn passwd_names_and_owner_words() {
        let passwd = "root:x:0:0::/root:/bin/sh\nkyle:x:1000:100::/home/kyle:/bin/sh\n";
        assert_eq!(passwd_name(passwd, 0).as_deref(), Some("root"));
        assert_eq!(passwd_name(passwd, 1000).as_deref(), Some("kyle"));
        assert_eq!(passwd_name(passwd, 5), None);
    }

    #[test]
    fn denied_messages_name_the_file_and_owner() {
        let path = Path::new("/mnt/w/b/gimbal-gateb.raw");
        assert_eq!(
            denied_message(path, true, Some("root".to_string())),
            "couldn't read /mnt/w/b/gimbal-gateb.raw: you aren't allowed to (it belongs to root)"
        );
        assert_eq!(
            denied_message(path, false, None),
            "couldn't change /mnt/w/b/gimbal-gateb.raw: you aren't allowed to"
        );
        assert_eq!(
            name_denied(path, true, "No such file or directory"),
            "No such file or directory"
        );
        assert!(
            name_denied(path, true, "Permission denied (os error 13)").starts_with("couldn't read")
        );
    }

    #[test]
    fn owner_bits_are_added_and_others_kept() {
        assert_eq!(with_owner_bits(0o000, false), 0o600);
        assert_eq!(with_owner_bits(0o044, false), 0o644);
        assert_eq!(with_owner_bits(0o055, true), 0o755);
        assert_eq!(with_owner_bits(0o4711, false), 0o4711);
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "gimbal-p2bs-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            // Give every entry its owner bits back so removal works.
            let _ = add_owner_bits(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_walk_finds_unreadable_files_and_locked_folders() {
        let me = Ids::current().unwrap();
        if me.uid == 0 {
            return; // root may do anything; nothing to find.
        }
        let scratch = Scratch::new("walk");
        let tree = scratch.0.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("ok.txt"), b"ok").unwrap();
        fs::write(tree.join("secret.txt"), b"no").unwrap();
        fs::write(tree.join("sub/inner.txt"), b"in").unwrap();
        std::os::unix::fs::symlink("secret.txt", tree.join("link")).unwrap();
        set_mode(&tree.join("secret.txt"), 0o000);

        let never = || false;
        let read = check_item(&tree, Need::Read, &me, &never);
        assert_eq!(read.problems, 1, "{read:?}");
        assert_eq!(read.first[0], (tree.join("secret.txt"), Problem::CantRead));
        assert_eq!(read.files, 4, "three files and a link");
        assert_eq!(read.folders, 2);
        assert!(!read.parent_locked);

        // A permanent delete doesn't read files: no problem there.
        let remove = check_item(&tree, Need::Remove, &me, &never);
        assert_eq!(remove.problems, 0);

        // A folder that can't be changed: its contents can't be removed.
        set_mode(&tree.join("sub"), 0o555);
        let remove = check_item(&tree, Need::Remove, &me, &never);
        assert_eq!(remove.problems, 1);
        assert_eq!(remove.first[0], (tree.join("sub"), Problem::CantRemove));
        // A copy only reads it.
        assert_eq!(check_item(&tree, Need::Read, &me, &never).problems, 1);

        // A folder that can't be opened.
        set_mode(&tree.join("sub"), 0o000);
        let read = check_item(&tree, Need::Read, &me, &never);
        assert!(read.first.contains(&(tree.join("sub"), Problem::CantOpen)));

        // The item's own folder locked.
        set_mode(&tree.join("sub"), 0o755);
        set_mode(&scratch.0, 0o555);
        let remove = check_item(&tree, Need::ReadAndRemove, &me, &never);
        assert!(remove.parent_locked);
        set_mode(&scratch.0, 0o755);

        // Cancel stops the walk.
        let walked = check_item(&tree, Need::Read, &me, &|| true);
        assert_eq!(walked.files + walked.folders, 0);
    }

    #[test]
    fn the_first_paths_are_capped() {
        let me = Ids::current().unwrap();
        if me.uid == 0 {
            return;
        }
        let scratch = Scratch::new("cap");
        for index in 0..8 {
            let path = scratch.0.join(format!("f{index}"));
            fs::write(&path, b"x").unwrap();
            set_mode(&path, 0o000);
        }
        let access = check_item(&scratch.0, Need::Read, &me, &|| false);
        assert_eq!(access.problems, 8);
        assert_eq!(access.first.len(), FIRST_PATHS);
        assert_eq!(access.owners, BTreeSet::from([me.uid]));
    }

    #[test]
    fn owner_bits_open_the_users_own_tree() {
        let scratch = Scratch::new("bits");
        let tree = scratch.0.join("t");
        fs::create_dir_all(tree.join("d")).unwrap();
        fs::write(tree.join("d/f"), b"x").unwrap();
        set_mode(&tree.join("d/f"), 0o044);
        set_mode(&tree.join("d"), 0o055);
        assert_eq!(add_owner_bits(&tree).unwrap(), 2);
        assert_eq!(fs::metadata(tree.join("d")).unwrap().mode() & 0o777, 0o755);
        assert_eq!(
            fs::metadata(tree.join("d/f")).unwrap().mode() & 0o777,
            0o644
        );
        assert_eq!(add_owner_bits(&tree).unwrap(), 0);
    }

    #[test]
    fn fat_exfat_and_ntfs_keep_no_owners() {
        for kind in ["vfat", "exfat", "ntfs", "ntfs3", "fuseblk"] {
            assert!(!filesystem_keeps_owners(kind), "{kind}");
        }
        for kind in ["btrfs", "ext4", "xfs", "tmpfs", ""] {
            assert!(filesystem_keeps_owners(kind), "{kind}");
        }
    }
}
