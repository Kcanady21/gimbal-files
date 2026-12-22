// SPDX-License-Identifier: GPL-3.0-or-later
//! The right-click menus, built as pure lists of registry commands.
//!
//! Every entry names a command from `fm-core`'s catalogue. The UI only turns
//! these values into buttons and runs the command, so a menu can never drift
//! away from the hotkeys.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use fm_core::admin::needs_admin;

/// The lock shown on administrator entries and administrator tabs.
pub use crate::look::icons::ADMIN_LOCK_ICON;

/// What the UI does when an entry is chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    /// Dispatch this command with these arguments.
    Command(Vec<(String, String)>),
    /// Open the rename popover for one item.
    Rename { path: PathBuf },
    /// Open the new-folder popover in this folder.
    NewFolder { folder: PathBuf },
    /// Open the new-file popover in this folder.
    NewFile { folder: PathBuf },
    /// Open the Compress… form for this selection.
    Compress { paths: Vec<PathBuf> },
    /// Choose a folder, then dispatch `command` with these sources and `to=`.
    ChooseFolder {
        command: &'static str,
        paths: Vec<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub command: &'static str,
    pub enabled: bool,
    pub action: MenuAction,
    /// A symbolic icon name shown before the label.
    pub icon: Option<&'static str>,
    /// The explanation shown when the entry is disabled, or on hover.
    pub tooltip: Option<&'static str>,
    /// A thin rule instead of a button. Separators carry no command.
    pub separator: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemInfo {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_file: bool,
    /// A real archive file A1 can read. A `.rar` or a file with an archive
    /// name but different bytes is not one.
    pub is_archive: bool,
    /// An archive by its bytes that Open launches with its app instead of
    /// entering, such as a `.docx` (P2bq): its menu offers Browse Contents.
    pub browse_contents: bool,
    /// The target's owner, following a symlink. `None` means missing or broken.
    pub owner_uid: Option<u32>,
}

fn path_args(paths: &[PathBuf]) -> Vec<(String, String)> {
    paths
        .iter()
        .map(|path| ("paths".to_string(), path.to_string_lossy().into_owned()))
        .collect()
}

fn item(label: &str, command: &'static str, action: MenuAction) -> MenuItem {
    MenuItem {
        label: label.to_string(),
        command,
        enabled: true,
        action,
        icon: None,
        tooltip: None,
        separator: false,
    }
}

fn separator() -> MenuItem {
    MenuItem {
        label: String::new(),
        command: "",
        enabled: false,
        action: MenuAction::Command(Vec::new()),
        icon: None,
        tooltip: None,
        separator: true,
    }
}

/// The one explanation a missing Baobab shows on both Disk Usage entries.
pub const BAOBAB_MISSING: &str = "Install baobab to see what uses the space";

/// The menu for a right-click on selected items. `current_uid` is the user's
/// uid when it could be read; without it no administrator entry is offered.
#[cfg(test)]
pub fn item_menu(items: &[ItemInfo], current_uid: Option<u32>) -> Vec<MenuItem> {
    item_menu_in_scope(items, current_uid, false, true, false)
}

/// The same menu, with the tab's scope and whether Baobab is installed.
/// Administrator tabs never offer an administrator entry: the current location
/// already is one.
#[cfg(test)]
pub fn item_menu_in_scope(
    items: &[ItemInfo],
    current_uid: Option<u32>,
    in_admin: bool,
    baobab: bool,
    in_trash: bool,
) -> Vec<MenuItem> {
    item_menu_for(items, current_uid, in_admin, baobab, in_trash, false)
}

/// The same menu with whether this is the file chooser, which must not offer
/// an archive extraction.
pub fn item_menu_for(
    items: &[ItemInfo],
    current_uid: Option<u32>,
    in_admin: bool,
    baobab: bool,
    in_trash: bool,
    in_portal: bool,
) -> Vec<MenuItem> {
    if items.is_empty() {
        return Vec::new();
    }

    let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
    let single = items.len() == 1;
    let single_folder = single.then(|| items.first().is_some_and(|item| item.is_dir));

    let mut menu = vec![item(
        "Open",
        "file.open",
        MenuAction::Command(path_args(&paths)),
    )];

    // P2aa: Open With sits directly under Open, and only when every selected
    // item is a file. Folders open in Gimbal. The command has no `app`
    // argument here, so the window opens the submenu instead of launching.
    if !in_admin && items.iter().all(|item| item.is_file && !item.is_dir) {
        menu.push(item(
            "Open With",
            "file.open-with",
            MenuAction::Command(path_args(&paths)),
        ));
    }

    if !in_admin
        && single
        && items[0].is_file
        && !items[0].is_dir
        && items[0]
            .owner_uid
            .zip(current_uid)
            .is_some_and(|(owner, current)| needs_admin(owner, current))
    {
        let mut admin = item(
            "Open as Administrator",
            "file.open-as-admin",
            MenuAction::Command(path_args(&paths)),
        );
        admin.icon = Some(ADMIN_LOCK_ICON);
        menu.push(admin);
    }

    // P2bf: right after the Open / Open With group. Every selected item must
    // be a real archive file A1 reads; a mixed selection shows neither.
    if !in_admin
        && !in_trash
        && !in_portal
        && items.iter().all(|item| item.is_file && item.is_archive)
    {
        menu.push(item(
            "Extract Here",
            "file.extract",
            MenuAction::Command(path_args(&paths)),
        ));
        menu.push(item(
            "Extract To…",
            "file.extract",
            MenuAction::ChooseFolder {
                command: "file.extract",
                paths: paths.clone(),
            },
        ));
    }

    // P2bq: a zip-based document opens in its app, so looking inside it is
    // its own entry, next to Extract. Plain archives don't need it: Open
    // already enters them.
    if !in_admin
        && !in_trash
        && !in_portal
        && single
        && items[0].is_file
        && items[0].is_archive
        && items[0].browse_contents
    {
        menu.push(item(
            "Browse Contents",
            "nav.go",
            MenuAction::Command(vec![(
                "path".to_string(),
                items[0].path.to_string_lossy().into_owned(),
            )]),
        ));
    }

    if items.len() >= 2 && items.iter().all(|item| item.is_dir) {
        menu.push(item(
            "Open in New Group",
            "group.open",
            MenuAction::Command(path_args(&paths)),
        ));
    }

    if single_folder == Some(true) {
        let folder = items[0].path.to_string_lossy().into_owned();
        menu.push(item(
            "Open in New Tab",
            "tab.new",
            MenuAction::Command(vec![("path".to_string(), folder.clone())]),
        ));
        // Kyle (Nov 17): a folder's own menu opens that folder in a new
        // window; the empty-space menu's New Window opens home instead.
        menu.push(item(
            "Open in New Window",
            "window.new",
            MenuAction::Command(vec![("path".to_string(), folder.clone())]),
        ));
        if !in_admin
            && items[0]
                .owner_uid
                .zip(current_uid)
                .is_some_and(|(owner, current)| needs_admin(owner, current))
        {
            let mut admin = item(
                "Open as Administrator",
                "tab.open-as-admin",
                MenuAction::Command(vec![("path".to_string(), folder)]),
            );
            admin.icon = Some(ADMIN_LOCK_ICON);
            menu.push(admin);
        }
    }

    if single {
        menu.push(item(
            "Rename…",
            "file.rename",
            MenuAction::Rename {
                path: items[0].path.clone(),
            },
        ));
    }

    menu.push(item(
        "Cut",
        "file.cut",
        MenuAction::Command(path_args(&paths)),
    ));
    menu.push(item(
        "Copy",
        "file.copy-to-clipboard",
        MenuAction::Command(path_args(&paths)),
    ));
    menu.push(item(
        "Copy To…",
        "file.copy",
        MenuAction::ChooseFolder {
            command: "file.copy",
            paths: paths.clone(),
        },
    ));
    menu.push(item(
        "Move To…",
        "file.move",
        MenuAction::ChooseFolder {
            command: "file.move",
            paths: paths.clone(),
        },
    ));
    // P2be: right after the copy/move group, before the destructive row.
    // Compress writes with std::fs, so it is never offered in an
    // administrator tab, and Trash rows use their own menu and its own page.
    if !in_admin && !in_trash {
        menu.push(item(
            "Compress…",
            "file.compress",
            MenuAction::Compress {
                paths: paths.clone(),
            },
        ));
    }
    menu.push(item(
        if in_admin {
            "Delete Permanently…"
        } else {
            "Move to Trash"
        },
        "file.trash",
        MenuAction::Command(path_args(&paths)),
    ));

    if single_folder == Some(true) {
        let folder = items[0].path.to_string_lossy().into_owned();
        menu.push(item(
            "Pin",
            "pins.add",
            MenuAction::Command(vec![("path".to_string(), folder.clone())]),
        ));

        // P2af: Disk Usage is next to Properties, for exactly one folder. It
        // stays visible when Baobab is missing, with the reason on hover.
        let mut usage = item(
            "Disk Usage",
            "app.disk-usage",
            MenuAction::Command(vec![("path".to_string(), folder)]),
        );
        usage.enabled = baobab;
        usage.tooltip = (!baobab).then_some(BAOBAB_MISSING);
        menu.push(usage);

        // Gimbal Manager M50 G: a project with its own installer, on a
        // system that has Gimbal Manager.
        if !in_portal
            && !in_trash
            && has_installer(&items[0].path)
            && find_on_path("gimbal-manager", std::env::var_os("PATH").as_deref()).is_some()
        {
            menu.push(item(
                "Install with Gimbal Manager…",
                "app.install-with-manager",
                MenuAction::Command(vec![(
                    "path".to_string(),
                    items[0].path.to_string_lossy().into_owned(),
                )]),
            ));
        }
    } else if items.len() == 1
        && !in_portal
        && !in_trash
        && is_tar_file(&items[0].path)
        && find_on_path("gimbal-manager", std::env::var_os("PATH").as_deref()).is_some()
    {
        // Gimbal Manager M52: a single tar-type file, checked by name only
        // (whether it holds an app is for Gimbal Manager's preview to say).
        menu.push(item(
            "Install with Gimbal Manager…",
            "app.install-with-manager",
            MenuAction::Command(vec![(
                "path".to_string(),
                items[0].path.to_string_lossy().into_owned(),
            )]),
        ));
    }

    // Properties is always the last entry, for files and folders and any
    // selection size.
    menu.push(item(
        "Properties",
        "file.properties",
        MenuAction::Command(path_args(&paths)),
    ));

    menu
}

/// The menu for a right-click on empty grid space.
#[cfg(test)]
pub fn background_menu(
    folder: &Path,
    undo_summary: Option<&str>,
    baobab: bool,
    clipboard_has_files: bool,
) -> Vec<MenuItem> {
    background_menu_in_scope(
        folder,
        undo_summary,
        baobab,
        clipboard_has_files,
        false,
        false,
        false,
    )
}

/// The same menu with the folder's ownership, the tab's scope and whether
/// hidden files are currently shown.
pub fn background_menu_in_scope(
    folder: &Path,
    undo_summary: Option<&str>,
    baobab: bool,
    clipboard_has_files: bool,
    folder_needs_admin: bool,
    in_admin: bool,
    show_hidden: bool,
) -> Vec<MenuItem> {
    let folder_text = folder.to_string_lossy().into_owned();
    let mut menu = Vec::new();

    if !in_admin && folder_needs_admin {
        let mut admin = item(
            "Open as Administrator",
            "tab.open-as-admin",
            MenuAction::Command(vec![("path".to_string(), folder_text.clone())]),
        );
        admin.icon = Some(ADMIN_LOCK_ICON);
        menu.push(admin);
    }

    // New Tab and New Window always open normal tabs and windows, never
    // another administrator tab, even inside one (P2af). The handler enforces
    // that; the menu only names the ordinary commands. Neither carries a
    // folder, so both open home (P2ap; Kyle, Nov 17). A folder's own menu has
    // Open in New Tab and Open in New Window for that folder.
    menu.push(item("New Tab", "tab.new", MenuAction::Command(Vec::new())));
    menu.push(item(
        "New Window",
        "window.new",
        MenuAction::Command(Vec::new()),
    ));

    menu.push(separator());

    if let Some(summary) = undo_summary {
        menu.push(item(
            &format!("Undo {summary}"),
            "file.undo",
            MenuAction::Command(Vec::new()),
        ));
    }

    menu.push(item(
        "New Folder…",
        "file.new-folder",
        MenuAction::NewFolder {
            folder: folder.to_path_buf(),
        },
    ));
    menu.push(item(
        "New File…",
        "file.new-file",
        MenuAction::NewFile {
            folder: folder.to_path_buf(),
        },
    ));

    let mut paste = item(
        "Paste",
        "file.paste",
        MenuAction::Command(vec![("in".to_string(), folder_text.clone())]),
    );
    paste.enabled = clipboard_has_files;
    menu.push(paste);

    menu.push(separator());

    menu.push(item(
        "Pin This Folder",
        "pins.add",
        MenuAction::Command(vec![("path".to_string(), folder_text.clone())]),
    ));
    menu.push(item(
        "Refresh",
        "nav.refresh",
        MenuAction::Command(Vec::new()),
    ));

    let mut usage = item(
        "Disk Usage",
        "app.disk-usage",
        MenuAction::Command(vec![("path".to_string(), folder_text.clone())]),
    );
    usage.enabled = baobab;
    usage.tooltip = (!baobab).then_some(BAOBAB_MISSING);
    menu.push(usage);

    menu.push(item(
        "Properties",
        "file.properties",
        MenuAction::Command(vec![("paths".to_string(), folder_text)]),
    ));

    // P2aj: the same app-wide switch as Ctrl+H and the Settings row. The
    // entry states the current setting in its label (`MenuItem` carries no
    // check state, and the brief's alternative was a label over a check
    // widget), and dispatches the no-argument flip.
    menu.push(item(
        if show_hidden {
            "Hide Hidden Files"
        } else {
            "Show Hidden Files"
        },
        "view.toggle-hidden",
        MenuAction::Command(Vec::new()),
    ));

    menu.push(separator());

    menu.push(item(
        "Settings…",
        "app.settings",
        MenuAction::Command(Vec::new()),
    ));

    menu
}

/// The item menu for one row inside an archive (P2bd, extended by P2bf and
/// P2bg).
///
/// A folder opens and copies out; a file also opens with a chosen app. Both
/// offer Extract To…, which copies that one row into a folder, and Properties,
/// which reads the same index the row came from.
pub fn archive_item_menu(is_folder: bool, paths: &[PathBuf]) -> Vec<MenuItem> {
    let mut menu = vec![item(
        "Open",
        "file.open",
        MenuAction::Command(path_args(paths)),
    )];
    if !is_folder {
        menu.push(item(
            "Open With",
            "file.open-with",
            MenuAction::Command(path_args(paths)),
        ));
    }
    menu.push(item(
        "Copy",
        "file.copy-to-clipboard",
        MenuAction::Command(path_args(paths)),
    ));
    menu.push(item(
        "Extract To…",
        "file.extract",
        MenuAction::ChooseFolder {
            command: "file.extract",
            paths: paths.to_vec(),
        },
    ));
    menu.push(item(
        "Properties",
        "file.properties",
        MenuAction::Command(path_args(paths)),
    ));
    menu
}

/// The empty-space menu inside an archive (P2bd, extended by P2bg): Extract
/// All To…, navigation, the view settings, then Properties of the archive as
/// a whole. No New Folder, New File, Paste, Pin or Disk Usage: all of those
/// act on a real folder.
pub fn archive_background_menu(
    show_hidden: bool,
    list_mode: bool,
    archive: &Path,
) -> Vec<MenuItem> {
    vec![
        item("New Tab", "tab.new", MenuAction::Command(Vec::new())),
        item("New Window", "window.new", MenuAction::Command(Vec::new())),
        separator(),
        item(
            "Extract All To…",
            "file.extract",
            MenuAction::ChooseFolder {
                command: "file.extract",
                paths: vec![archive.to_path_buf()],
            },
        ),
        item("Refresh", "nav.refresh", MenuAction::Command(Vec::new())),
        item(
            if list_mode {
                "Switch to Grid View"
            } else {
                "Switch to List View"
            },
            "view.toggle-mode",
            MenuAction::Command(Vec::new()),
        ),
        item(
            if show_hidden {
                "Hide Hidden Files"
            } else {
                "Show Hidden Files"
            },
            "view.toggle-hidden",
            MenuAction::Command(Vec::new()),
        ),
        separator(),
        item("Settings…", "app.settings", MenuAction::Command(Vec::new())),
        // The archive's own summary, as the folder background menu's
        // Properties row is the folder's.
        item(
            "Properties",
            "file.properties",
            MenuAction::Command(vec![(
                "paths".to_string(),
                archive.to_string_lossy().into_owned(),
            )]),
        ),
    ]
}

/// Whether a file name ends with a tar archive extension (Gimbal Manager
/// M52). The menu goes by name only; the preview checks the archive's bytes.
pub fn is_tar_file(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    [
        ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tbz", ".tar.zst", ".tzst",
        ".tar",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Whether a folder holds a project's own installer: a Nix flake or an
/// installer script (Gimbal Manager's M50 G list).
pub fn has_installer(folder: &std::path::Path) -> bool {
    ["flake.nix", "install.sh", "install", "setup.sh"]
        .iter()
        .any(|f| folder.join(f).is_file())
}

/// Find one executable on a `PATH`-shaped string. Used for `baobab`, which the
/// Disk Usage entry runs when it is installed.
pub fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    for directory in path.to_string_lossy().split(':') {
        if directory.is_empty() {
            continue;
        }
        let candidate = Path::new(directory).join(name);
        let Ok(metadata) = std::fs::metadata(&candidate) else {
            continue;
        };
        if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {

    #[test]
    fn tar_file_names_are_spotted() {
        for ok in [
            "Antigravity.tar.gz",
            "a.tgz",
            "zen.linux-x86_64.tar.xz",
            "b.txz",
            "c.tar.bz2",
            "d.tbz2",
            "e.tar.zst",
            "f.tzst",
            "g.tar",
        ] {
            assert!(is_tar_file(std::path::Path::new(ok)), "{ok}");
        }
        for bad in ["app.zip", "app.deb", "app.AppImage", "notes.txt", "tar"] {
            assert!(!is_tar_file(std::path::Path::new(bad)), "{bad}");
        }
    }

    #[test]
    fn a_project_with_its_own_installer_is_spotted() {
        let dir = std::env::temp_dir().join(format!("fm-installer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!has_installer(&dir));
        std::fs::write(dir.join("README.md"), "x").unwrap();
        assert!(!has_installer(&dir));
        for name in ["flake.nix", "install.sh", "install", "setup.sh"] {
            std::fs::write(dir.join(name), "").unwrap();
            assert!(has_installer(&dir), "{name}");
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        // A folder by that name isn't an installer.
        std::fs::create_dir_all(dir.join("install")).unwrap();
        assert!(!has_installer(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
    use super::*;
    use fm_core::command::COMMANDS;

    const CURRENT_UID: u32 = 1000;

    fn owned_file(name: &str) -> ItemInfo {
        ItemInfo {
            path: PathBuf::from(format!("/tmp/{name}")),
            is_dir: false,
            is_file: true,
            is_archive: false,
            browse_contents: false,
            owner_uid: Some(CURRENT_UID),
        }
    }

    fn unowned_file(name: &str) -> ItemInfo {
        ItemInfo {
            path: PathBuf::from(format!("/tmp/{name}")),
            is_dir: false,
            is_file: true,
            is_archive: false,
            browse_contents: false,
            owner_uid: Some(0),
        }
    }

    fn archive_file(name: &str) -> ItemInfo {
        ItemInfo {
            path: PathBuf::from(format!("/tmp/{name}")),
            is_dir: false,
            is_file: true,
            is_archive: true,
            browse_contents: false,
            owner_uid: Some(CURRENT_UID),
        }
    }

    fn zip_document(name: &str) -> ItemInfo {
        ItemInfo {
            browse_contents: true,
            ..archive_file(name)
        }
    }

    #[test]
    fn a_zip_based_document_offers_browse_contents_and_a_zip_does_not() {
        let menu = item_menu(&[zip_document("report.docx")], Some(CURRENT_UID));
        assert_eq!(
            labels(&menu)[..5],
            [
                "Open",
                "Open With",
                "Extract Here",
                "Extract To…",
                "Browse Contents"
            ]
        );
        let browse = menu
            .iter()
            .find(|item| item.label == "Browse Contents")
            .expect("the Browse Contents entry");
        assert_eq!(browse.command, "nav.go");
        assert_eq!(
            browse.action,
            MenuAction::Command(vec![("path".to_string(), "/tmp/report.docx".to_string())])
        );

        let zip = item_menu(&[archive_file("a.zip")], Some(CURRENT_UID));
        assert!(!labels(&zip).contains(&"Browse Contents"));
        let two = item_menu(
            &[zip_document("a.docx"), zip_document("b.docx")],
            Some(CURRENT_UID),
        );
        assert!(!labels(&two).contains(&"Browse Contents"));
        for (in_admin, in_trash, in_portal) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let menu = item_menu_for(
                &[zip_document("a.docx")],
                Some(CURRENT_UID),
                in_admin,
                true,
                in_trash,
                in_portal,
            );
            assert!(!labels(&menu).contains(&"Browse Contents"));
        }
    }

    fn folder(name: &str) -> ItemInfo {
        ItemInfo {
            path: PathBuf::from(format!("/tmp/{name}")),
            is_dir: true,
            is_file: false,
            is_archive: false,
            browse_contents: false,
            owner_uid: Some(CURRENT_UID),
        }
    }

    fn labels(menu: &[MenuItem]) -> Vec<&str> {
        menu.iter()
            .filter(|item| !item.separator)
            .map(|item| item.label.as_str())
            .collect()
    }

    /// Labels and separators in order, so the background menu's shape is one
    /// readable assertion.
    fn shape(menu: &[MenuItem]) -> Vec<String> {
        menu.iter()
            .map(|item| {
                if item.separator {
                    "|".to_string()
                } else {
                    item.label.clone()
                }
            })
            .collect()
    }

    #[test]
    fn one_file_has_no_folder_only_entries() {
        let menu = item_menu(&[owned_file("a.txt")], Some(CURRENT_UID));
        assert_eq!(
            labels(&menu),
            [
                "Open",
                "Open With",
                "Rename…",
                "Cut",
                "Copy",
                "Copy To…",
                "Move To…",
                "Compress…",
                "Move to Trash",
                "Properties",
            ]
        );
        assert!(menu.iter().all(|item| item.enabled));
    }

    #[test]
    fn open_with_sits_under_open_for_files_and_not_for_folders_or_mixes() {
        let one = item_menu(&[owned_file("a.txt")], Some(CURRENT_UID));
        assert_eq!(labels(&one)[..2], ["Open", "Open With"]);
        let entry = one
            .iter()
            .find(|item| item.command == "file.open-with")
            .expect("the Open With entry");
        assert_eq!(
            entry.action,
            MenuAction::Command(vec![("paths".to_string(), "/tmp/a.txt".to_string())])
        );

        let many = item_menu(
            &[owned_file("a.txt"), owned_file("b.txt")],
            Some(CURRENT_UID),
        );
        assert!(labels(&many).contains(&"Open With"));

        let folder_menu = item_menu(&[folder("docs")], Some(CURRENT_UID));
        assert!(!labels(&folder_menu).contains(&"Open With"));

        let mixed = item_menu(&[owned_file("a.txt"), folder("docs")], Some(CURRENT_UID));
        assert!(!labels(&mixed).contains(&"Open With"));
    }

    #[test]
    fn a_file_the_user_does_not_own_gets_open_as_administrator_after_open_with() {
        let menu = item_menu(&[unowned_file("root-owned.txt")], Some(CURRENT_UID));
        assert_eq!(
            labels(&menu)[..3],
            ["Open", "Open With", "Open as Administrator"]
        );
        let admin = menu
            .iter()
            .find(|item| item.command == "file.open-as-admin")
            .expect("the administrator entry");
        assert_eq!(admin.icon, Some(ADMIN_LOCK_ICON));
        assert_eq!(
            admin.action,
            MenuAction::Command(vec![(
                "paths".to_string(),
                "/tmp/root-owned.txt".to_string()
            )])
        );
    }

    #[test]
    fn a_file_the_user_owns_has_no_administrator_entry() {
        let menu = item_menu(&[owned_file("mine.txt")], Some(CURRENT_UID));
        assert!(!labels(&menu).contains(&"Open as Administrator"));
    }

    #[test]
    fn a_folder_or_several_files_have_no_administrator_entry() {
        let folder_menu = item_menu(&[folder("docs")], Some(CURRENT_UID));
        assert!(!labels(&folder_menu).contains(&"Open as Administrator"));

        let mut root_folder = folder("root-docs");
        root_folder.owner_uid = Some(0);
        let owned_folder_menu = item_menu(&[root_folder], Some(CURRENT_UID));
        let entry = owned_folder_menu
            .iter()
            .find(|item| item.command == "tab.open-as-admin")
            .expect("a folder the user does not own opens as administrator");
        assert_eq!(entry.icon, Some(ADMIN_LOCK_ICON));
        assert_eq!(
            entry.action,
            MenuAction::Command(vec![("path".to_string(), "/tmp/root-docs".to_string())])
        );
        assert!(
            !item_menu_in_scope(&[folder("root-docs")], Some(CURRENT_UID), true, true, false)
                .iter()
                .any(|item| item.command == "tab.open-as-admin"),
            "no administrator entry inside an administrator tab"
        );

        let many = item_menu(
            &[unowned_file("a.txt"), unowned_file("b.txt")],
            Some(CURRENT_UID),
        );
        assert!(!labels(&many).contains(&"Open as Administrator"));
    }

    #[test]
    fn an_unknown_current_uid_does_not_offer_an_administrator_entry() {
        let menu = item_menu(&[unowned_file("root-owned.txt")], None);
        assert!(!labels(&menu).contains(&"Open as Administrator"));
    }

    #[test]
    fn a_broken_link_has_no_administrator_entry() {
        let broken = ItemInfo {
            path: PathBuf::from("/tmp/broken-link"),
            is_dir: false,
            is_file: false,
            is_archive: false,
            browse_contents: false,
            owner_uid: None,
        };
        let menu = item_menu(&[broken], Some(CURRENT_UID));
        assert!(!labels(&menu).contains(&"Open as Administrator"));
    }

    #[test]
    fn an_administrator_tab_hides_open_with_and_the_admin_entry() {
        let menu = item_menu_in_scope(
            &[unowned_file("root.txt")],
            Some(CURRENT_UID),
            true,
            true,
            false,
        );
        assert!(!labels(&menu).contains(&"Open With"));
        assert!(!labels(&menu).contains(&"Open as Administrator"));
    }

    #[test]
    fn several_files_cannot_be_renamed_or_pinned() {
        let menu = item_menu(
            &[owned_file("a.txt"), owned_file("b.txt")],
            Some(CURRENT_UID),
        );
        let labels = labels(&menu);
        assert!(!labels.contains(&"Rename…"));
        assert!(!labels.contains(&"Open in New Tab"));
        assert!(!labels.contains(&"Open in New Window"));
        assert!(!labels.contains(&"Pin"));
        assert!(labels.contains(&"Move to Trash"));
    }

    #[test]
    fn one_folder_gets_open_in_new_tab_and_pin() {
        let menu = item_menu(&[folder("docs")], Some(CURRENT_UID));
        let labels = labels(&menu);
        assert!(labels.contains(&"Open in New Tab"));
        let tab_at = labels.iter().position(|label| *label == "Open in New Tab");
        let window_at = labels
            .iter()
            .position(|label| *label == "Open in New Window");
        assert_eq!(
            window_at,
            tab_at.map(|at| at + 1),
            "right under Open in New Tab"
        );
        let new_window = menu
            .iter()
            .find(|item| item.command == "window.new")
            .unwrap();
        assert_eq!(
            new_window.action,
            MenuAction::Command(vec![("path".to_string(), "/tmp/docs".to_string())])
        );
        assert!(labels.contains(&"Pin"));
        assert!(labels.contains(&"Disk Usage"));
        assert_eq!(labels.last().copied(), Some("Properties"));
        let new_tab = menu.iter().find(|item| item.command == "tab.new").unwrap();
        assert_eq!(
            new_tab.action,
            MenuAction::Command(vec![("path".to_string(), "/tmp/docs".to_string())])
        );
    }

    #[test]
    fn properties_is_last_for_every_selection_and_disk_usage_needs_one_folder() {
        let selections = [
            vec![owned_file("a.txt")],
            vec![owned_file("a.txt"), owned_file("b.txt")],
            vec![folder("docs")],
            vec![folder("docs"), folder("more")],
            vec![owned_file("a.txt"), folder("docs")],
        ];
        for selection in selections {
            let menu = item_menu(&selection, Some(CURRENT_UID));
            assert_eq!(
                menu.last().map(|item| (item.label.as_str(), item.command)),
                Some(("Properties", "file.properties"))
            );
            let disk = menu
                .iter()
                .filter(|item| item.command == "app.disk-usage")
                .count();
            let expected = usize::from(selection.len() == 1 && selection[0].is_dir);
            assert_eq!(disk, expected, "{selection:?}");
        }
    }

    #[test]
    fn a_folder_disk_usage_entry_is_disabled_with_the_reason_when_baobab_is_missing() {
        let menu = item_menu_in_scope(&[folder("docs")], Some(CURRENT_UID), false, false, false);
        let usage = menu
            .iter()
            .find(|item| item.command == "app.disk-usage")
            .expect("Disk Usage stays visible");
        assert!(!usage.enabled);
        assert_eq!(usage.tooltip, Some(BAOBAB_MISSING));
        assert_eq!(
            usage.action,
            MenuAction::Command(vec![("path".to_string(), "/tmp/docs".to_string())])
        );
    }

    #[test]
    fn several_folders_get_open_in_new_group_after_open_in_view_order() {
        let menu = item_menu(&[folder("a"), folder("b"), folder("c")], Some(CURRENT_UID));
        assert_eq!(labels(&menu)[..2], ["Open", "Open in New Group"]);
        let entry = menu
            .iter()
            .find(|item| item.command == "group.open")
            .unwrap();
        assert_eq!(
            entry.action,
            MenuAction::Command(vec![
                ("paths".to_string(), "/tmp/a".to_string()),
                ("paths".to_string(), "/tmp/b".to_string()),
                ("paths".to_string(), "/tmp/c".to_string()),
            ])
        );
    }

    #[test]
    fn compress_sits_after_move_to_for_files_and_folders_but_not_in_admin_or_trash() {
        for selection in [
            vec![owned_file("a.txt")],
            vec![folder("docs")],
            vec![owned_file("a.txt"), folder("docs")],
        ] {
            let menu = item_menu(&selection, Some(CURRENT_UID));
            let names = labels(&menu);
            let move_to = names
                .iter()
                .position(|label| *label == "Move To…")
                .expect("Move To…");
            assert_eq!(names.get(move_to + 1), Some(&"Compress…"), "{selection:?}");
            assert_eq!(names.get(move_to + 2), Some(&"Move to Trash"));
            let entry = menu
                .iter()
                .find(|item| item.command == "file.compress")
                .expect("Compress…");
            assert_eq!(
                entry.action,
                MenuAction::Compress {
                    paths: selection.iter().map(|item| item.path.clone()).collect(),
                }
            );
        }

        assert!(
            !labels(&item_menu_in_scope(
                &[owned_file("a.txt")],
                Some(CURRENT_UID),
                true,
                true,
                false
            ))
            .contains(&"Compress…"),
            "an administrator tab writes with std::fs and cannot compress"
        );
        assert!(
            !labels(&item_menu_in_scope(
                &[owned_file("a.txt")],
                Some(CURRENT_UID),
                false,
                true,
                true
            ))
            .contains(&"Compress…"),
            "a Trash row has no Compress…"
        );
    }

    #[test]
    fn a_file_in_the_selection_has_no_open_in_new_group() {
        let menu = item_menu(
            &[folder("docs"), owned_file("a.txt"), folder("more")],
            Some(CURRENT_UID),
        );
        assert!(!labels(&menu).contains(&"Open in New Group"));
    }

    #[test]
    fn one_folder_alone_has_no_open_in_new_group() {
        let menu = item_menu(&[folder("docs")], Some(CURRENT_UID));
        assert!(!labels(&menu).contains(&"Open in New Group"));
    }

    #[test]
    fn a_mix_has_no_single_item_entries() {
        let menu = item_menu(&[owned_file("a.txt"), folder("docs")], Some(CURRENT_UID));
        let labels = labels(&menu);
        assert!(!labels.contains(&"Rename…"));
        assert!(!labels.contains(&"Open in New Tab"));
        assert!(!labels.contains(&"Pin"));
        assert!(labels.contains(&"Cut"));
    }

    #[test]
    fn empty_space_gets_the_reviewed_background_menu_in_order() {
        let menu = background_menu(Path::new("/tmp"), None, true, false);
        assert_eq!(
            shape(&menu),
            [
                "New Tab",
                "New Window",
                "|",
                "New Folder…",
                "New File…",
                "Paste",
                "|",
                "Pin This Folder",
                "Refresh",
                "Disk Usage",
                "Properties",
                "Show Hidden Files",
                "|",
                "Settings…",
            ]
        );
        let paste = menu
            .iter()
            .find(|item| item.command == "file.paste")
            .unwrap();
        assert!(
            !paste.enabled,
            "paste is insensitive with no clipboard files"
        );
        let usage = menu
            .iter()
            .find(|item| item.command == "app.disk-usage")
            .unwrap();
        assert!(usage.enabled);
        assert!(
            menu.iter()
                .filter(|item| !item.separator)
                .all(|item| COMMANDS.iter().any(|command| command.name == item.command)),
            "every entry is a registry command"
        );
    }

    #[test]
    fn new_file_sits_beside_new_folder_and_stays_bound_to_this_folder() {
        let menu = background_menu(Path::new("/tmp/docs"), None, true, false);
        let labels = labels(&menu);
        let folder = labels
            .iter()
            .position(|label| *label == "New Folder…")
            .expect("New Folder…");
        assert_eq!(labels.get(folder + 1), Some(&"New File…"));
        let new_file = menu
            .iter()
            .find(|item| item.command == "file.new-file")
            .expect("New File…");
        assert_eq!(
            new_file.action,
            MenuAction::NewFile {
                folder: PathBuf::from("/tmp/docs")
            }
        );
        assert!(new_file.enabled);
    }

    #[test]
    fn new_window_carries_no_folder_even_inside_an_admin_tab() {
        // Kyle (Nov 17): the empty-space menu's New Window opens home.
        for in_admin in [false, true] {
            let menu = background_menu_in_scope(
                Path::new("/tmp/docs"),
                None,
                true,
                true,
                false,
                in_admin,
                false,
            );
            let entry = menu
                .iter()
                .find(|item| item.command == "window.new")
                .expect("New Window");
            assert_eq!(entry.action, MenuAction::Command(Vec::new()));
            assert!(entry.enabled);
            assert!(
                !menu.iter().any(|item| item.command == "tab.open-as-admin"),
                "New Window is an ordinary command"
            );
        }
    }

    #[test]
    fn new_tab_carries_no_folder_even_inside_an_admin_tab() {
        // P2ap: the empty-space menu's New Tab opens home, not this folder.
        for in_admin in [false, true] {
            let menu = background_menu_in_scope(
                Path::new("/tmp/docs"),
                None,
                true,
                true,
                false,
                in_admin,
                false,
            );
            let entry = menu
                .iter()
                .find(|item| item.command == "tab.new")
                .expect("New Tab");
            assert_eq!(entry.action, MenuAction::Command(Vec::new()));
            assert!(entry.enabled);
            assert!(
                !menu.iter().any(|item| item.command == "tab.open-as-admin"),
                "New Tab is an ordinary command"
            );
        }
    }

    #[test]
    fn undo_is_first_in_its_section_when_there_is_something_to_undo() {
        let menu = background_menu(Path::new("/tmp"), Some("restored 2 items"), true, true);
        assert_eq!(
            shape(&menu)[..6],
            [
                "New Tab",
                "New Window",
                "|",
                "Undo restored 2 items",
                "New Folder…",
                "New File…"
            ]
        );
        let undo = menu
            .iter()
            .find(|item| item.command == "file.undo")
            .unwrap();
        assert!(undo.enabled);
    }

    #[test]
    fn disk_usage_stays_visible_and_explains_a_missing_baobab() {
        let menu = background_menu(Path::new("/tmp"), None, false, true);
        let usage = menu
            .iter()
            .find(|item| item.command == "app.disk-usage")
            .unwrap();
        assert!(!usage.enabled);
        assert_eq!(usage.tooltip, Some(BAOBAB_MISSING));
    }

    #[test]
    fn the_hidden_files_entry_states_the_setting_and_flips_it() {
        let off = background_menu(Path::new("/tmp"), None, true, false);
        let entry = off
            .iter()
            .find(|item| item.command == "view.toggle-hidden")
            .expect("the entry is in every background menu");
        assert_eq!(entry.label, "Show Hidden Files");
        assert_eq!(entry.action, MenuAction::Command(Vec::new()));
        assert!(entry.enabled);

        let on = background_menu_in_scope(Path::new("/tmp"), None, true, false, false, false, true);
        let entry = on
            .iter()
            .find(|item| item.command == "view.toggle-hidden")
            .expect("the entry stays while hidden files are shown");
        assert_eq!(entry.label, "Hide Hidden Files");

        // The entry sits in the Pin / Refresh / Disk Usage / Properties
        // section, last in it, and never inside the Settings… separator tail.
        let shape = shape(&off);
        let properties = shape
            .iter()
            .position(|label| label == "Properties")
            .unwrap();
        assert_eq!(shape[properties + 1], "Show Hidden Files");
        assert_eq!(shape[properties + 2], "|");
    }

    #[test]
    fn settings_is_the_last_background_entry_and_the_folder_properties_entry_is_last_before_it() {
        let menu = background_menu(Path::new("/tmp"), None, true, true);
        assert_eq!(shape(&menu).last().unwrap(), "Settings…");
        assert_eq!(menu.last().unwrap().command, "app.settings");
        let properties = menu
            .iter()
            .find(|item| item.command == "file.properties")
            .expect("the folder Properties entry");
        assert_eq!(properties.label, "Properties");
        assert_eq!(
            properties.action,
            MenuAction::Command(vec![("paths".to_string(), "/tmp".to_string())])
        );
    }

    #[test]
    fn extract_here_and_to_are_offered_on_archives_only_and_after_the_open_group() {
        let menu = item_menu(&[archive_file("a.zip")], Some(CURRENT_UID));
        let shown = labels(&menu);
        let open = shown
            .iter()
            .position(|label| *label == "Open With")
            .unwrap();
        let here = shown
            .iter()
            .position(|label| *label == "Extract Here")
            .unwrap();
        let to = shown
            .iter()
            .position(|label| *label == "Extract To…")
            .unwrap();
        assert!(here == open + 1, "{shown:?}");
        assert!(to == here + 1, "{shown:?}");

        let mixed = item_menu(
            &[archive_file("a.zip"), owned_file("b.txt")],
            Some(CURRENT_UID),
        );
        let shown = labels(&mixed);
        assert!(!shown.contains(&"Extract Here"));
        assert!(!shown.contains(&"Extract To…"));

        for (admin, trash, portal) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let menu = item_menu_for(
                &[archive_file("a.zip")],
                Some(CURRENT_UID),
                admin,
                true,
                trash,
                portal,
            );
            let shown = labels(&menu);
            assert!(!shown.contains(&"Extract Here"), "{shown:?}");
            assert!(!shown.contains(&"Extract To…"), "{shown:?}");
        }
    }

    #[test]
    fn an_archive_row_opens_copies_extracts_and_shows_properties() {
        let paths = vec![PathBuf::from("/tmp/a.zip/docs")];
        assert_eq!(
            labels(&archive_item_menu(true, &paths)),
            ["Open", "Copy", "Extract To…", "Properties"]
        );
        assert_eq!(
            labels(&archive_item_menu(false, &paths)),
            ["Open", "Open With", "Copy", "Extract To…", "Properties"]
        );
    }

    #[test]
    fn the_archive_background_menu_has_refresh_the_view_items_and_properties() {
        assert_eq!(
            shape(&archive_background_menu(
                false,
                false,
                Path::new("/tmp/a.zip")
            )),
            [
                "New Tab",
                "New Window",
                "|",
                "Extract All To…",
                "Refresh",
                "Switch to List View",
                "Show Hidden Files",
                "|",
                "Settings…",
                "Properties"
            ]
        );
        let menu = archive_background_menu(true, true, Path::new("/tmp/a.zip"));
        let labels = labels(&menu);
        assert!(labels.contains(&"Hide Hidden Files"));
        assert!(labels.contains(&"Switch to Grid View"));
        assert!(labels.contains(&"Properties"));
        for forbidden in [
            "New Folder…",
            "New File…",
            "Paste",
            "Pin This Folder",
            "Disk Usage",
            "Undo",
        ] {
            assert!(
                !labels.contains(&forbidden),
                "{forbidden} must not be in an archive's empty-space menu"
            );
        }
        // The archive's own path, not the folder inside it, names the summary.
        let properties = menu
            .iter()
            .find(|item| item.command == "file.properties")
            .expect("Properties");
        assert_eq!(
            properties.action,
            MenuAction::Command(vec![("paths".to_string(), "/tmp/a.zip".to_string())])
        );
    }

    #[test]
    fn every_entry_is_a_registry_command() {
        let menus = [
            item_menu(&[owned_file("a.txt")], Some(CURRENT_UID)),
            item_menu(&[unowned_file("root-owned.txt")], Some(CURRENT_UID)),
            item_menu(&[folder("docs")], Some(CURRENT_UID)),
            item_menu(&[owned_file("a.txt"), folder("docs")], Some(CURRENT_UID)),
            background_menu(Path::new("/tmp"), Some("restored 1 item"), true, true),
            archive_item_menu(true, &[PathBuf::from("/tmp/a.zip/docs")]),
            archive_item_menu(false, &[PathBuf::from("/tmp/a.zip/a.txt")]),
            archive_background_menu(false, false, Path::new("/tmp/a.zip")),
            archive_background_menu(true, true, Path::new("/tmp/a.zip")),
        ];
        for menu in menus {
            for item in menu.into_iter().filter(|item| !item.separator) {
                assert!(
                    COMMANDS.iter().any(|command| command.name == item.command),
                    "{} is not in the catalogue",
                    item.command
                );
            }
        }
    }
}
