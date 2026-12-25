// SPDX-License-Identifier: GPL-3.0-or-later
//! Full drives (P2bl; Kyle's Dec 8 copy of `~/Documents` to a second drive).
//!
//! `space_short`: before a copy or move starts, whether its target drive has
//! room for it, after the conflict answers (a skipped item writes nothing, a
//! move within one filesystem is a rename). It warns; it never refuses, since
//! btrfs and network free-space figures are estimates.
//!
//! `trash_location`: whether a path is a trash folder or inside one, so
//! Delete there explains instead of failing with GIO's "Invalid argument".

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use gio::prelude::*;

use super::{Action, Decision, Decisions, Plan, Request, home_trash, trash_fits, tree_size};
use crate::admin::Scope;

/// A copy or move that doesn't fit on its target drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceShort {
    /// The bytes the job writes there.
    pub needed: u64,
    /// Free on the target drive.
    pub free: u64,
    /// The target drive's name, for the dialog.
    pub volume: String,
    /// Some replaced item goes to a Trash on this same drive (the main
    /// one), so it still takes up space here.
    pub replaced_stays: bool,
}

/// The bytes a planned copy or move writes on its target drive, net of what
/// a Replace frees there, and whether a replaced item stays on that drive.
/// Pure on the facts given: `size_of` and `same_device` are looked up by the
/// caller (tests pass their own).
pub fn needed_bytes(
    plan: &Plan,
    decisions: &Decisions,
    size_of: &dyn Fn(&Path) -> u64,
    same_device: &dyn Fn(&Path, &Path) -> bool,
    replaced_stays_here: &dyn Fn(&Path) -> bool,
) -> (u64, bool) {
    let mut needed: u64 = 0;
    let mut freed: u64 = 0;
    let mut stays = false;
    for step in &plan.steps {
        if !matches!(step.action, Action::Copy | Action::Move) {
            continue;
        }
        let (Some(source), Some(target)) = (&step.source, &step.target) else {
            continue;
        };
        let decision = step
            .decision_key()
            .and_then(|key| decisions.decision_for(&key));
        match step.conflict {
            None => {}
            Some(conflict) if conflict.needs_decision() => match decision {
                Some(decision) if !conflict.allows(decision) => continue,
                Some(Decision::KeepBoth) => {}
                Some(Decision::Replace) => {
                    // The old target goes to the Trash: on the main drive it
                    // stays there (still taking space); from another drive it
                    // leaves this one (P2bm).
                    if replaced_stays_here(target) {
                        stays = true;
                    } else {
                        freed = freed.saturating_add(size_of(target));
                    }
                }
                _ => continue,
            },
            Some(_) => continue,
        }
        if step.action == Action::Move
            && let Some(folder) = target.parent()
            && same_device(source, folder)
        {
            continue;
        }
        needed = needed.saturating_add(size_of(source));
    }
    (needed.saturating_sub(freed), stays)
}

/// Whether a planned copy or move of the user's own files fits on its target
/// drive with the margin (`trash_fits`: the larger of 1 GiB and 1%).
/// `None` when it fits or the drive's free space isn't known. Logs one line.
pub fn space_short(plan: &Plan, decisions: &Decisions) -> Option<SpaceShort> {
    let to = match &plan.request {
        Request::Copy { to, .. } | Request::Move { to, .. } => to,
        _ => return None,
    };
    if plan.scope != Scope::User || plan.target_scope != Scope::User {
        return None;
    }
    let device = |path: &Path| home_trash::device_near(path);
    let home_trash = home_trash::home_trash();
    let (needed, replaced_stays) = needed_bytes(
        plan,
        decisions,
        &|path| tree_size(path).bytes,
        &|source, folder| fs::symlink_metadata(source).ok().map(|m| m.dev()) == device(folder),
        &|target| device(target) == device(&home_trash),
    );
    if needed == 0 {
        return None;
    }
    let (free, size) = super::filesystem_room(to)?;
    let fits = trash_fits(needed, free, size);
    super::log_event(&format!(
        "space check: needs {needed}, free {free}{}",
        if fits {
            String::new()
        } else {
            format!(", short {}", needed.saturating_sub(free))
        }
    ));
    if fits {
        return None;
    }
    Some(SpaceShort {
        needed,
        free,
        volume: volume_name(to),
        replaced_stays,
    })
}

/// A drive's name for a dialog: its mount's name, or "your main drive" for
/// the home folder's filesystem.
pub fn volume_name(path: &Path) -> String {
    let existing = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .unwrap_or(path);
    if home_trash::device_near(existing) == home_trash::device_near(&glib::home_dir()) {
        return "your main drive".to_string();
    }
    if let Ok(mount) = gio::File::for_path(existing).find_enclosing_mount(gio::Cancellable::NONE) {
        return mount.name().to_string();
    }
    existing
        .ancestors()
        .find(|ancestor| {
            ancestor.parent().is_none_or(|parent| {
                home_trash::device_near(parent) != home_trash::device_near(ancestor)
            })
        })
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "this drive".to_string())
}

/// A trash folder a path is, or is inside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashLocation {
    /// The trash folder itself: `<data_home>/Trash`, `…/.Trash-<uid>` or
    /// `…/.Trash/<uid>`.
    pub trash: PathBuf,
    /// The path is inside it, not the folder itself.
    pub inside: bool,
}

/// Whether `path` is a trash folder or inside one: the home trash under
/// `data_home`, or a drive's `.Trash-<uid>` or `.Trash/<uid>`. Compared by
/// whole path components (`.Trash-1000-old` isn't one).
pub fn trash_location(path: &Path, data_home: &Path, uid: u32) -> Option<TrashLocation> {
    let home = data_home.join("Trash");
    if path.starts_with(&home) {
        return Some(TrashLocation {
            inside: path != home,
            trash: home,
        });
    }
    let per_user = format!(".Trash-{uid}");
    let uid_text = uid.to_string();
    let mut so_far = PathBuf::new();
    let components: Vec<Component<'_>> = path.components().collect();
    for (index, component) in components.iter().enumerate() {
        so_far.push(component);
        let Component::Normal(name) = component else {
            continue;
        };
        let trash = if *name == per_user.as_str() {
            Some(so_far.clone())
        } else if *name == ".Trash"
            && let Some(Component::Normal(next)) = components.get(index + 1)
            && *next == uid_text.as_str()
        {
            Some(so_far.join(next))
        } else {
            None
        };
        if let Some(trash) = trash {
            return Some(TrashLocation {
                inside: path != trash,
                trash,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fileops::{Conflict, ItemKey, Step};

    fn plan(steps: Vec<Step>) -> Plan {
        Plan {
            request: Request::Copy {
                paths: Vec::new(),
                to: PathBuf::from("/d"),
                scope: Scope::User,
                target_scope: Scope::User,
                helper: false,
            },
            steps,
            undo: None,
            problem: None,
            password_need: None,
            scope: Scope::User,
            target_scope: Scope::User,
            trash_room: None,
        }
    }

    fn step(action: Action, source: &str, conflict: Option<Conflict>) -> Step {
        let name = Path::new(source).file_name().unwrap();
        Step {
            action,
            source: Some(PathBuf::from(source)),
            target: Some(Path::new("/d").join(name)),
            conflict,
            keep_both: false,
            trash: None,
        }
    }

    #[test]
    fn needed_bytes_follow_the_answers() {
        let plan = plan(vec![
            step(Action::Copy, "/a/new", None),
            step(Action::Copy, "/a/skip", Some(Conflict::TargetExists)),
            step(Action::Copy, "/a/both", Some(Conflict::TargetExists)),
            step(Action::Copy, "/a/repl", Some(Conflict::TargetExists)),
            step(Action::Move, "/same/renamed", None),
            step(Action::Move, "/other/moved", None),
            step(Action::Copy, "/a/gone", Some(Conflict::MissingSource)),
        ]);
        let mut decisions = Decisions::from_plan(&plan);
        decisions.answer(ItemKey::path("/a/skip"), Decision::Skip, false);
        decisions.answer(ItemKey::path("/a/both"), Decision::KeepBoth, false);
        decisions.answer(ItemKey::path("/a/repl"), Decision::Replace, false);
        let size = |path: &Path| match path.to_str().unwrap() {
            "/d/repl" => 30,
            _ => 100,
        };
        let same = |source: &Path, _: &Path| source.starts_with("/same");
        // The replaced item leaves this drive: it frees its 30 bytes.
        let (needed, stays) = needed_bytes(&plan, &decisions, &size, &same, &|_| false);
        assert_eq!((needed, stays), (400 - 30, false));
        // On the main drive it stays in the Trash here: nothing is freed.
        let (needed, stays) = needed_bytes(&plan, &decisions, &size, &same, &|_| true);
        assert_eq!((needed, stays), (400, true));
    }

    #[test]
    fn trash_folders_are_recognised_by_whole_components() {
        let data = Path::new("/home/k/.local/share");
        let at = |path: &str| trash_location(Path::new(path), data, 1000);
        assert_eq!(
            at("/home/k/.local/share/Trash"),
            Some(TrashLocation {
                trash: PathBuf::from("/home/k/.local/share/Trash"),
                inside: false
            })
        );
        assert!(at("/home/k/.local/share/Trash/files/a.txt").unwrap().inside);
        assert_eq!(
            at("/mnt/drive/.Trash-1000").unwrap().trash,
            Path::new("/mnt/drive/.Trash-1000")
        );
        assert!(at("/mnt/drive/.Trash-1000/files/deep/x").unwrap().inside);
        assert_eq!(
            at("/mnt/drive/.Trash/1000/files/x").unwrap().trash,
            Path::new("/mnt/drive/.Trash/1000")
        );
        assert_eq!(at("/mnt/drive/.Trash-1000-old"), None);
        assert_eq!(at("/mnt/drive/.Trash-1001"), None);
        assert_eq!(at("/home/k/Documents/Trash"), None);
        assert_eq!(at("/mnt/drive/.Trash"), None);
    }
}
