// SPDX-License-Identifier: GPL-3.0-or-later
//! Places whose files run code (P2bk, M1).
//!
//! The file chooser portal honours an app's `current_folder` and
//! `current_name`, as Nautilus does, and saves on Enter. A sandboxed app could
//! ask to save `notes.desktop` in `~/.config/autostart` and get write access to
//! a file that runs outside the sandbox at the next login. The picker asks
//! before answering with a path in one of these places. It never refuses, and
//! the list is deliberately short: a rule against every hidden folder would
//! fire on `~/.var/app/<id>` (every Flatpak's own data) and train people to
//! click through it.
//!
//! One table, so the next entry is a one-line change.

use std::path::{Component, Path, PathBuf};

/// The folders the table is relative to. The caller passes `$HOME`,
/// `glib::user_config_dir()` and `glib::user_data_dir()`; tests pass scratch
/// values. An XDG folder outside the home folder still counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Places {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub data_home: PathBuf,
}

/// Why a path is a place where programs start, for the warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLocation {
    /// The folder or file of the table entry that matched.
    pub place: PathBuf,
    /// One sentence for the dialog.
    pub reason: &'static str,
}

#[derive(Clone, Copy)]
enum Base {
    Home,
    Config,
    Data,
}

#[derive(Clone, Copy)]
enum Kind {
    /// The folder itself and anything in it.
    Tree,
    /// Exactly that file.
    File,
}

struct Entry {
    base: Base,
    relative: &'static str,
    kind: Kind,
    reason: &'static str,
}

const AUTOSTART: &str = "Files here start automatically when you log in.";
const SERVICES: &str = "Files here are background services that can start on their own.";
const ENVIRONMENT: &str = "Files here change the environment of every program you run.";
const LAUNCHERS: &str = "Files here become app launchers and can replace existing ones.";
const BIN: &str = "Programs here run in place of ones with the same name.";
const SSH: &str = "Files here control who can log in to this computer and what SSH runs.";
const SHELL_DIR: &str = "Your shell runs these files when it starts.";
const SHELL_FILE: &str = "Your shell or session runs this file when it starts.";

const fn tree(base: Base, relative: &'static str, reason: &'static str) -> Entry {
    Entry {
        base,
        relative,
        kind: Kind::Tree,
        reason,
    }
}

const fn file(relative: &'static str) -> Entry {
    Entry {
        base: Base::Home,
        relative,
        kind: Kind::File,
        reason: SHELL_FILE,
    }
}

const ENTRIES: &[Entry] = &[
    tree(Base::Config, "autostart", AUTOSTART),
    tree(Base::Config, "systemd/user", SERVICES),
    tree(Base::Data, "systemd/user", SERVICES),
    tree(Base::Config, "environment.d", ENVIRONMENT),
    tree(Base::Data, "applications", LAUNCHERS),
    tree(Base::Home, ".local/bin", BIN),
    tree(Base::Home, "bin", BIN),
    tree(Base::Home, ".ssh", SSH),
    tree(Base::Config, "fish", SHELL_DIR),
    tree(Base::Home, ".bashrc.d", SHELL_DIR),
    file(".bashrc"),
    file(".bash_profile"),
    file(".bash_login"),
    file(".profile"),
    file(".zshrc"),
    file(".zshenv"),
    file(".zprofile"),
    file(".zlogin"),
    file(".xprofile"),
    file(".xinitrc"),
    file(".xsession"),
    file(".pam_environment"),
];

/// The first table entry `target` falls in, or `None`.
///
/// The path is checked as given (with `.` and `..` resolved by name), and
/// again with its nearest existing ancestor canonicalized, so
/// `~/link-to-autostart/x.desktop` is caught. A canonicalize error falls back
/// to the plain check, never to "safe". Matching is by path components, so
/// `~/.config/autostart-old/x` and `~/binaries` don't match.
pub fn run_location(target: &Path, places: &Places) -> Option<RunLocation> {
    let plain = normalize(target);
    let mut targets = vec![plain.clone()];
    if let Some(real) = canonical_with_existing_ancestor(&plain)
        && real != plain
    {
        targets.push(real);
    }
    for entry in ENTRIES {
        let base = match entry.base {
            Base::Home => &places.home,
            Base::Config => &places.config_home,
            Base::Data => &places.data_home,
        };
        let place = normalize(&base.join(entry.relative));
        let mut places_to_check = vec![place.clone()];
        if let Some(real) = canonical_with_existing_ancestor(&place)
            && real != place
        {
            places_to_check.push(real);
        }
        for candidate in &targets {
            for root in &places_to_check {
                let hit = match entry.kind {
                    Kind::Tree => candidate.starts_with(root),
                    Kind::File => candidate == root,
                };
                if hit {
                    return Some(RunLocation {
                        place,
                        reason: entry.reason,
                    });
                }
            }
        }
    }
    None
}

/// `.` dropped and `..` applied by name, without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` with its nearest existing ancestor resolved through
/// `fs::canonicalize` and the missing rest joined back on. `None` when no
/// ancestor resolves.
fn canonical_with_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut existing = path;
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        rest.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places() -> Places {
        Places {
            home: PathBuf::from("/home/ada"),
            config_home: PathBuf::from("/home/ada/.config"),
            data_home: PathBuf::from("/home/ada/.local/share"),
        }
    }

    fn reason(path: &str) -> Option<&'static str> {
        run_location(Path::new(path), &places()).map(|hit| hit.reason)
    }

    #[test]
    fn every_folder_row_matches_the_folder_a_file_and_a_nested_file() {
        for (folder, sentence) in [
            ("/home/ada/.config/autostart", AUTOSTART),
            ("/home/ada/.config/systemd/user", SERVICES),
            ("/home/ada/.local/share/systemd/user", SERVICES),
            ("/home/ada/.config/environment.d", ENVIRONMENT),
            ("/home/ada/.local/share/applications", LAUNCHERS),
            ("/home/ada/.local/bin", BIN),
            ("/home/ada/bin", BIN),
            ("/home/ada/.ssh", SSH),
            ("/home/ada/.config/fish", SHELL_DIR),
            ("/home/ada/.bashrc.d", SHELL_DIR),
        ] {
            assert_eq!(reason(folder), Some(sentence), "{folder}");
            assert_eq!(reason(&format!("{folder}/x")), Some(sentence), "{folder}/x");
            assert_eq!(
                reason(&format!("{folder}/a/b/c.desktop")),
                Some(sentence),
                "{folder} nested"
            );
        }
        let hit = run_location(
            Path::new("/home/ada/.config/autostart/x.desktop"),
            &places(),
        )
        .unwrap();
        assert_eq!(hit.place, PathBuf::from("/home/ada/.config/autostart"));
    }

    #[test]
    fn file_rows_match_only_that_name() {
        for name in [
            ".bashrc",
            ".bash_profile",
            ".bash_login",
            ".profile",
            ".zshrc",
            ".zshenv",
            ".zprofile",
            ".zlogin",
            ".xprofile",
            ".xinitrc",
            ".xsession",
            ".pam_environment",
        ] {
            assert_eq!(
                reason(&format!("/home/ada/{name}")),
                Some(SHELL_FILE),
                "{name}"
            );
            assert_eq!(reason(&format!("/home/ada/{name}.bak")), None, "{name}.bak");
            assert_eq!(reason(&format!("/home/ada/{name}/x")), None, "{name}/x");
            assert_eq!(
                reason(&format!("/home/ada/Documents/{name}")),
                None,
                "{name} elsewhere"
            );
        }
    }

    #[test]
    fn near_misses_do_not_match() {
        for path in [
            "/home/ada/.config/autostart-old/x.desktop",
            "/home/ada/binaries",
            "/home/ada/binaries/x",
            "/home/ada/.bashrc.bak",
            "/home/ada/.var/app/org.example.App/config/autostart/x.desktop",
            "/home/ada/.var/app/org.example.App/data/applications/x.desktop",
            "/home/ada/Documents/autostart/x.desktop",
            "/home/ada/Documents/report.txt",
            "/home/ada/.config/gimbal-files/config.toml",
            "/home/ada",
            "/home/ada/.config",
        ] {
            assert_eq!(reason(path), None, "{path}");
        }
    }

    #[test]
    fn dot_and_dot_dot_are_resolved_by_name() {
        assert_eq!(
            reason("/home/ada/Documents/../.config/./autostart/x.desktop"),
            Some(AUTOSTART)
        );
    }

    #[test]
    fn xdg_folders_outside_home_still_count() {
        let places = Places {
            home: PathBuf::from("/home/ada"),
            config_home: PathBuf::from("/srv/ada-config"),
            data_home: PathBuf::from("/srv/ada-data"),
        };
        let hit = |path: &str| run_location(Path::new(path), &places).map(|hit| hit.reason);
        assert_eq!(hit("/srv/ada-config/autostart/x.desktop"), Some(AUTOSTART));
        assert_eq!(hit("/srv/ada-data/applications/x.desktop"), Some(LAUNCHERS));
        assert_eq!(hit("/home/ada/.config/autostart/x.desktop"), None);
        assert_eq!(hit("/home/ada/.local/bin/x"), Some(BIN));
    }

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch_home(name: &str) -> (Scratch, Places) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "gimbal-p2bk-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(home.join(".config/autostart")).unwrap();
        let places = Places {
            home: home.clone(),
            config_home: home.join(".config"),
            data_home: home.join(".local/share"),
        };
        (Scratch(home), places)
    }

    #[test]
    fn a_symlinked_parent_is_caught_after_canonicalizing() {
        let (scratch, places) = scratch_home("link");
        let link = scratch.0.join("link-to-autostart");
        std::os::unix::fs::symlink(scratch.0.join(".config/autostart"), &link).unwrap();
        let hit = run_location(&link.join("notes.desktop"), &places).map(|hit| hit.reason);
        assert_eq!(hit, Some(AUTOSTART));
        // A link elsewhere stays fine.
        std::fs::create_dir_all(scratch.0.join("Documents")).unwrap();
        let docs = scratch.0.join("link-to-docs");
        std::os::unix::fs::symlink(scratch.0.join("Documents"), &docs).unwrap();
        assert_eq!(run_location(&docs.join("a.txt"), &places), None);
    }

    #[test]
    fn a_missing_final_component_matches_through_its_existing_ancestor() {
        let (scratch, places) = scratch_home("missing");
        let link = scratch.0.join("cfg");
        std::os::unix::fs::symlink(scratch.0.join(".config"), &link).unwrap();
        // autostart exists; new/deeper/x.desktop doesn't.
        let target = link.join("autostart/new/deeper/x.desktop");
        assert_eq!(
            run_location(&target, &places).map(|hit| hit.reason),
            Some(AUTOSTART)
        );
        // A path whose ancestors don't exist at all falls back to the plain check.
        assert_eq!(
            run_location(Path::new("/nonexistent-p2bk/x"), &places),
            None
        );
    }
}
