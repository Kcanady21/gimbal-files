// SPDX-License-Identifier: GPL-3.0-or-later
//! The V1 catalogue. This table is the single source of truth: menus,
//! hotkeys, the agent socket and the CLI all read it, so a command exists
//! exactly when it is listed here.

use super::{
    ArgKind, ArgSpec, Caller, CommandSpec, ContextSource, Effect, Presence, caller_allowed,
};

const SIDES: &[&str] = &["left", "right"];
const SECTIONS: &[&str] = &["recent", "devices", "internal", "remote"];
const SORT_BY: &[&str] = &["name", "modified", "size", "type", "created"];
const SORT_ORDER: &[&str] = &["ascending", "descending"];
const SORT_SCOPE: &[&str] = &["folder", "global"];
const VIEW_MODES: &[&str] = &["grid", "list"];
/// The archive formats Compress… offers, in menu order. ZIP is the default.
const COMPRESS_FORMATS: &[&str] = &["zip", "7z", "tar.gz", "tar.xz"];
const TITLE_BARS: &[&str] = &["gimbal", "desktop"];

const PATH_FROM_CURRENT_FOLDER: ArgSpec = ArgSpec {
    name: "path",
    kind: ArgKind::Path,
    presence: Presence::Context(ContextSource::CurrentFolder),
    default: None,
};

const OPTIONAL_FOLDER: ArgSpec = ArgSpec {
    name: "path",
    kind: ArgKind::Path,
    presence: Presence::Optional,
    default: None,
};

const PATHS_FROM_SELECTION: ArgSpec = ArgSpec {
    name: "paths",
    kind: ArgKind::Paths,
    presence: Presence::Context(ContextSource::Selection),
    default: None,
};

const REQUIRED_PATH: ArgSpec = ArgSpec {
    name: "path",
    kind: ArgKind::Path,
    presence: Presence::Required,
    default: None,
};

const REQUIRED_PATHS: ArgSpec = ArgSpec {
    name: "paths",
    kind: ArgKind::Paths,
    presence: Presence::Required,
    default: None,
};

const REQUIRED_NAME: ArgSpec = ArgSpec {
    name: "name",
    kind: ArgKind::Text,
    presence: Presence::Required,
    default: None,
};

const REQUIRED_INDEX: ArgSpec = ArgSpec {
    name: "index",
    kind: ArgKind::Int {
        min: 0,
        max: i64::MAX,
    },
    presence: Presence::Required,
    default: None,
};

const REQUIRED_FROM: ArgSpec = ArgSpec {
    name: "from",
    kind: ArgKind::Int {
        min: 0,
        max: i64::MAX,
    },
    presence: Presence::Required,
    default: None,
};

const REQUIRED_TO_INDEX: ArgSpec = ArgSpec {
    name: "to",
    kind: ArgKind::Int {
        min: 0,
        max: i64::MAX,
    },
    presence: Presence::Required,
    default: None,
};

const REQUIRED_DESTINATION: ArgSpec = ArgSpec {
    name: "to",
    kind: ArgKind::Path,
    presence: Presence::Required,
    default: None,
};

/// P2bs: what Make Mine runs afterwards: `trash`, `move` or `none`.
const OPTIONAL_THEN: ArgSpec = ArgSpec {
    name: "then",
    kind: ArgKind::Text,
    presence: Presence::Optional,
    default: None,
};

/// P2bs: the destination of the move that Make Mine continues.
const OPTIONAL_DESTINATION: ArgSpec = ArgSpec {
    name: "to",
    kind: ArgKind::Path,
    presence: Presence::Optional,
    default: None,
};

const TRASH_ITEMS: ArgSpec = ArgSpec {
    name: "items",
    kind: ArgKind::TrashItems,
    presence: Presence::Required,
    default: None,
};

const REQUIRED_ACCELERATOR: ArgSpec = ArgSpec {
    name: "accelerator",
    kind: ArgKind::Text,
    presence: Presence::Required,
    default: None,
};

const BINDABLE_COMMAND: ArgSpec = ArgSpec {
    name: "command",
    kind: ArgKind::Text,
    presence: Presence::Required,
    default: None,
};

const OPTIONAL_COMMAND: ArgSpec = ArgSpec {
    name: "command",
    kind: ArgKind::Text,
    presence: Presence::Optional,
    default: None,
};

/// The two commands the file-chooser dialog answers with. They are explicit
/// clicks or one keyboard shortcut on a visible dialog, so the CLI and the
/// agent are refused before a handler.
pub const PICKER_COMMANDS: &[&str] = &["picker.accept", "picker.cancel"];

/// The V1 catalogue, in the order menus and `gimbal-files-cli commands` show
/// it. Do not add or drop commands here without Kyle's review.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "app.quit",
        summary: "Quit Gimbal Files.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "app.disk-usage",
        summary: "Show a folder's disk usage in the system analyser.",
        effect: Effect::Launch,
        undo: false,
        arguments: &[PATH_FROM_CURRENT_FOLDER],
    },
    // Gimbal Manager M50 G: a project folder cloned by hand (a flake or an
    // installer script) goes to Gimbal Manager, which checks it before
    // anything is installed. Window-only, like the other launches with a
    // dialog of their own.
    CommandSpec {
        name: "app.install-with-manager",
        summary: "Check a project folder's installer in Gimbal Manager.",
        effect: Effect::Launch,
        undo: false,
        arguments: &[PATH_FROM_CURRENT_FOLDER],
    },
    // P2af: the empty-space menu's Settings… row. It is UI-only: the handler
    // opens the same popover as the main menu, anchored on the main menu
    // button.
    CommandSpec {
        name: "app.settings",
        summary: "Open the Settings menu.",
        effect: Effect::System,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "window.new",
        summary: "Open a new window at home, or at a folder when one is given.",
        effect: Effect::View,
        undo: false,
        arguments: &[OPTIONAL_FOLDER],
    },
    CommandSpec {
        name: "window.close",
        summary: "Close the current window.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "tab.new",
        summary: "Open a new tab at home, or at a folder when one is given.",
        effect: Effect::View,
        undo: false,
        arguments: &[OPTIONAL_FOLDER],
    },
    CommandSpec {
        name: "tab.close",
        summary: "Close the current tab.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "tab.close-selected",
        summary: "Close the selected tabs.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "tab.focus",
        summary: "Focus the tab at an index.",
        effect: Effect::View,
        undo: false,
        arguments: &[REQUIRED_INDEX],
    },
    CommandSpec {
        name: "tab.move",
        summary: "Move a tab to another index.",
        effect: Effect::View,
        undo: false,
        arguments: &[REQUIRED_FROM, REQUIRED_TO_INDEX],
    },
    CommandSpec {
        name: "tab.open-in-new-window",
        summary: "Open the current tab in a new window.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "tab.open-in-own-tab",
        summary: "Copy a split tile into its own tab.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    // P2z: an administrator folder tab. A System effect keeps both commands
    // off the agent socket and CLI; inside the UI, a tab is only ever opened
    // after the folder, its owner and the GVfs mount have been checked.
    CommandSpec {
        name: "tab.open-as-admin",
        summary: "Open a folder you do not own as an administrator tab.",
        effect: Effect::System,
        undo: false,
        arguments: &[REQUIRED_PATH],
    },
    CommandSpec {
        name: "tab.leave-admin",
        summary: "Turn the administrator tab back into a normal tab in place.",
        effect: Effect::System,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "group.open",
        summary: "Open folders as one tiled group.",
        effect: Effect::View,
        undo: false,
        arguments: &[REQUIRED_PATHS],
    },
    CommandSpec {
        name: "group.split",
        summary: "Split the selected tabs into a tiled group.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "group.close",
        summary: "Close the current group.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "group.rename",
        summary: "Rename the current group.",
        effect: Effect::View,
        undo: false,
        arguments: &[REQUIRED_NAME],
    },
    CommandSpec {
        name: "group.add-tab",
        summary: "Add the current tab to a group.",
        effect: Effect::View,
        undo: false,
        arguments: &[ArgSpec {
            name: "group",
            kind: ArgKind::Int {
                min: 0,
                max: i64::MAX,
            },
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "split.add-column",
        summary: "Add a column to the split at its right end.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.move-tile-left",
        summary: "Move the focused tile to the column on its left.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.move-tile-right",
        summary: "Move the focused tile to the column on its right, or a new column.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.move-tile-up",
        summary: "Move the focused tile up in its column.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.move-tile-down",
        summary: "Move the focused tile down in its column.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.focus-left",
        summary: "Focus the tile on the left.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.focus-right",
        summary: "Focus the tile on the right.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.focus-up",
        summary: "Focus the tile above.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.focus-down",
        summary: "Focus the tile below.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.focus-previous",
        summary: "Focus the previous tile in reading order.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "split.focus-next",
        summary: "Focus the next tile in reading order.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "nav.go",
        summary: "Go to a folder.",
        effect: Effect::View,
        undo: false,
        arguments: &[REQUIRED_PATH],
    },
    CommandSpec {
        name: "nav.back",
        summary: "Go back in this tab's history.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "nav.forward",
        summary: "Go forward in this tab's history.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "nav.up",
        summary: "Go to the parent folder.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "nav.refresh",
        summary: "Reload the current folder.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "nav.focus-path",
        summary: "Focus the path bar.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "search.open",
        summary: "Open search, optionally with a query.",
        effect: Effect::View,
        undo: false,
        arguments: &[ArgSpec {
            name: "query",
            kind: ArgKind::Text,
            presence: Presence::Optional,
            default: None,
        }],
    },
    CommandSpec {
        name: "selection.all",
        summary: "Select every item.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "selection.none",
        summary: "Clear the selection.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "file.open",
        summary: "Open files with their default application.",
        effect: Effect::Launch,
        undo: false,
        arguments: &[PATHS_FROM_SELECTION],
    },
    // P2af: a read-only Properties window for the selected items. It is a
    // System command, so the agent socket and CLI never reach its handler;
    // the UI and the configurable <Alt>Return hotkey do.
    CommandSpec {
        name: "file.properties",
        summary: "Show the selected items' properties.",
        effect: Effect::System,
        undo: false,
        arguments: &[PATHS_FROM_SELECTION],
    },
    // P2aa: with an `app`, launch the selected files with that installed
    // application. Without one, the UI opens the Open With submenu; the
    // catalogue keeps the argument optional so that one command can also
    // describe the menu action. Both this and `file.set-default-app` are
    // System, so the agent socket and CLI refuse them.
    CommandSpec {
        name: "file.open-with",
        summary: "Open files with an application you choose.",
        effect: Effect::System,
        undo: false,
        arguments: &[
            ArgSpec {
                name: "app",
                kind: ArgKind::Text,
                presence: Presence::Optional,
                default: None,
            },
            PATHS_FROM_SELECTION,
        ],
    },
    CommandSpec {
        name: "file.set-default-app",
        summary: "Make an application the default for a content type.",
        effect: Effect::System,
        undo: false,
        arguments: &[
            ArgSpec {
                name: "app",
                kind: ArgKind::Text,
                presence: Presence::Required,
                default: None,
            },
            ArgSpec {
                name: "type",
                kind: ArgKind::Text,
                presence: Presence::Required,
                default: None,
            },
        ],
    },
    // P2y: one file the user does not own, through GVfs's admin:// or KIO's
    // admin: backend. A System effect keeps it off the agent socket and CLI.
    CommandSpec {
        name: "file.open-as-admin",
        summary: "Open one file you do not own with its default application as administrator.",
        effect: Effect::System,
        undo: false,
        arguments: &[PATHS_FROM_SELECTION],
    },
    // P2bs: the blocked-job dialog's administrator choices. System effects
    // and UI-only handlers: never the agent socket, the CLI or a shortcut.
    CommandSpec {
        name: "file.delete-as-admin",
        summary: "Permanently delete files you aren't allowed to remove, as administrator.",
        effect: Effect::System,
        undo: false,
        arguments: &[REQUIRED_PATHS],
    },
    CommandSpec {
        name: "file.take-ownership",
        summary: "Make files yours as administrator, then move them or put them in the trash.",
        effect: Effect::System,
        undo: false,
        arguments: &[REQUIRED_PATHS, OPTIONAL_THEN, OPTIONAL_DESTINATION],
    },
    CommandSpec {
        name: "file.copy-as-admin",
        summary: "Copy files you aren't allowed to read, as administrator; the copies are yours.",
        effect: Effect::System,
        undo: false,
        arguments: &[REQUIRED_PATHS, REQUIRED_DESTINATION],
    },
    CommandSpec {
        name: "file.trash",
        summary: "Move files to the trash.",
        effect: Effect::Files,
        undo: true,
        arguments: &[PATHS_FROM_SELECTION],
    },
    CommandSpec {
        name: "file.copy",
        summary: "Copy files into a folder.",
        effect: Effect::Files,
        undo: true,
        arguments: &[PATHS_FROM_SELECTION, REQUIRED_DESTINATION],
    },
    CommandSpec {
        name: "file.move",
        summary: "Move files into a folder.",
        effect: Effect::Files,
        undo: true,
        arguments: &[PATHS_FROM_SELECTION, REQUIRED_DESTINATION],
    },
    // P2be: pack the selection into a new archive beside it. ZIP is the
    // default; the required `name` keeps it off the hotkey list.
    CommandSpec {
        name: "file.compress",
        summary: "Compress the selected items into a new archive.",
        effect: Effect::Files,
        undo: true,
        arguments: &[
            PATHS_FROM_SELECTION,
            REQUIRED_NAME,
            ArgSpec {
                name: "format",
                kind: ArgKind::Choice(COMPRESS_FORMATS),
                presence: Presence::Optional,
                default: Some("zip"),
            },
        ],
    },
    // P2bf: pull an archive's contents out. Without `to` it is Extract Here;
    // with it, Extract To…. A required `paths` keeps it off the hotkey list.
    CommandSpec {
        name: "file.extract",
        summary: "Extract an archive's contents into a folder.",
        effect: Effect::Files,
        undo: true,
        arguments: &[
            REQUIRED_PATHS,
            ArgSpec {
                name: "to",
                kind: ArgKind::Path,
                presence: Presence::Optional,
                default: None,
            },
        ],
    },
    CommandSpec {
        name: "file.rename",
        summary: "Rename one file in place.",
        effect: Effect::Files,
        undo: true,
        arguments: &[
            ArgSpec {
                name: "path",
                kind: ArgKind::Path,
                presence: Presence::Context(ContextSource::Selection),
                default: None,
            },
            REQUIRED_NAME,
        ],
    },
    CommandSpec {
        name: "file.new-folder",
        summary: "Create a new folder.",
        effect: Effect::Files,
        undo: true,
        arguments: &[
            REQUIRED_NAME,
            ArgSpec {
                name: "in",
                kind: ArgKind::Path,
                presence: Presence::Context(ContextSource::CurrentFolder),
                default: None,
            },
        ],
    },
    // P2ai: a zero-byte file from the background menu. It is UI-only so a
    // hotkey, CLI or agent can never choose a name to create. Creation adds no
    // undo record, so the previous entry stays available.
    CommandSpec {
        name: "file.new-file",
        summary: "Create a new empty file.",
        effect: Effect::Files,
        undo: false,
        arguments: &[
            REQUIRED_NAME,
            ArgSpec {
                name: "in",
                kind: ArgKind::Path,
                presence: Presence::Context(ContextSource::CurrentFolder),
                default: None,
            },
        ],
    },
    CommandSpec {
        name: "file.undo",
        summary: "Undo the last file operation.",
        effect: Effect::Files,
        undo: false,
        arguments: &[],
    },
    // Clipboard commands (Kyle approved adding them, Nov 2). Cut and copy only
    // put the files on the clipboard; paste is the file operation.
    CommandSpec {
        name: "file.cut",
        summary: "Put files on the clipboard to move them.",
        effect: Effect::View,
        undo: false,
        arguments: &[PATHS_FROM_SELECTION],
    },
    CommandSpec {
        name: "file.copy-to-clipboard",
        summary: "Put files on the clipboard to copy them.",
        effect: Effect::View,
        undo: false,
        arguments: &[PATHS_FROM_SELECTION],
    },
    CommandSpec {
        name: "file.paste",
        summary: "Copy or move the clipboard's files into a folder.",
        effect: Effect::Files,
        undo: true,
        arguments: &[ArgSpec {
            name: "in",
            kind: ArgKind::Path,
            presence: Presence::Context(ContextSource::CurrentFolder),
            default: None,
        }],
    },
    CommandSpec {
        name: "trash.open",
        summary: "Open the trash.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "trash.restore",
        summary: "Restore trash items to their original locations.",
        effect: Effect::Files,
        undo: true,
        arguments: &[TRASH_ITEMS],
    },
    // Kyle approved permanent emptying on Nov 2. It stays an explicitly
    // clicked UI operation: the registry refuses every other caller.
    CommandSpec {
        name: "trash.empty",
        summary: "Permanently delete the confirmed trash snapshot.",
        effect: Effect::Files,
        undo: false,
        arguments: &[],
    },
    // Kyle approved permanent deletion of selected Trash items on Nov 3.
    // The items are required and validated; this command never means the whole
    // Trash. It stays an explicitly clicked UI operation: the registry refuses
    // every other caller.
    CommandSpec {
        name: "trash.delete-permanently",
        summary: "Permanently delete the selected Trash items.",
        effect: Effect::Files,
        undo: false,
        arguments: &[TRASH_ITEMS],
    },
    CommandSpec {
        name: "preview.edit",
        summary: "Edit the file shown in the preview.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "preview.discard",
        summary: "Discard edits to the previewed file.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "preview.save",
        summary: "Save edits to the previewed file.",
        effect: Effect::Files,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "preview.save-as",
        summary: "Save the previewed file to a new path.",
        effect: Effect::Files,
        undo: false,
        arguments: &[REQUIRED_PATH],
    },
    // P2bb: who draws the title bar. The required choice makes the command
    // unbindable; the Settings rows are its only caller in practice.
    CommandSpec {
        name: "look.set-title-bar",
        summary: "Choose whether Gimbal or the desktop draws the window title bar.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "title_bar",
            kind: ArgKind::Choice(TITLE_BARS),
            presence: Presence::Required,
            default: None,
        }],
    },
    // P2bb: a window's type cannot change after it is built. This UI-only
    // action rebuilds every open window from the same workspace model.
    CommandSpec {
        name: "look.reopen-windows",
        summary: "Rebuild every open window so the title-bar choice applies.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "view.set-scale",
        summary: "Set the interface scale.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "scale",
            kind: ArgKind::Number {
                min: crate::config::MIN_SCALE_HUNDREDTHS,
                max: crate::config::MAX_SCALE_HUNDREDTHS,
                step: Some(5),
            },
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "view.zoom-in",
        summary: "Increase the interface scale by one step.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "view.zoom-out",
        summary: "Decrease the interface scale by one step.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "view.split-gap-larger",
        summary: "Widen the gap between split panes by one step.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "view.split-gap-smaller",
        summary: "Narrow the gap between split panes by one step.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "view.split-gap-reset",
        summary: "Reset the gap between split panes.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "view.set-opacity",
        summary: "Set the window background opacity.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "opacity",
            kind: ArgKind::Number {
                min: 0,
                max: 100,
                step: None,
            },
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "view.toggle-sidebar",
        summary: "Show or hide a sidebar.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "side",
            kind: ArgKind::Choice(SIDES),
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "view.toggle-section",
        summary: "Expand or collapse a sidebar section.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "section",
            kind: ArgKind::Choice(SECTIONS),
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "view.set-sort",
        summary: "Set the sort order.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[
            ArgSpec {
                name: "by",
                kind: ArgKind::Choice(SORT_BY),
                presence: Presence::Required,
                default: None,
            },
            ArgSpec {
                name: "order",
                kind: ArgKind::Choice(SORT_ORDER),
                presence: Presence::Required,
                default: None,
            },
            ArgSpec {
                name: "scope",
                kind: ArgKind::Choice(SORT_SCOPE),
                presence: Presence::Optional,
                default: Some("folder"),
            },
        ],
    },
    // Kyle approved removing a folder's sort exception on Nov 4. It acts on
    // the focused tab's folder and falls back to the global sort.
    CommandSpec {
        name: "view.clear-folder-sort",
        summary: "Clear this folder's sort rule and use the global one.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    // P2aj: one app-wide switch for hidden names. Both entries carry the same
    // caller rule as the other `view.*` Settings commands: an agent that can
    // re-sort a grid or hide a sidebar can also show or hide names, because
    // the change lists different names and touches no file.
    CommandSpec {
        name: "view.set-hidden",
        summary: "Show or hide files whose names begin with a dot.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "enabled",
            kind: ArgKind::Bool,
            presence: Presence::Required,
            default: None,
        }],
    },
    // The no-argument flip the Ctrl+H hotkey and the empty-space menu use.
    CommandSpec {
        name: "view.toggle-hidden",
        summary: "Turn hidden files on when they are off, and off when they are on.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    // P2ba: one app-wide presentation setting. `set-mode` needs a mode and is
    // therefore not bindable; the no-argument flip is what the header button
    // and a shortcut use.
    CommandSpec {
        name: "view.set-mode",
        summary: "Show folders as a grid or a list.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "mode",
            kind: ArgKind::Choice(VIEW_MODES),
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "view.toggle-mode",
        summary: "Switch between the grid and the list.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[],
    },
    // P2as: the Settings shortcut editor. Every entry is a UI-only Settings
    // command; the registry refuses the agent socket, the CLI and hotkeys
    // before a handler or a config write, so an agent can never rebind
    // Delete. The dialog validates the accelerator with GTK; fm-core only
    // checks that the target is bindable and the accelerator is not empty.
    CommandSpec {
        name: "hotkey.set",
        summary: "Bind a keyboard shortcut to a command.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[REQUIRED_ACCELERATOR, BINDABLE_COMMAND],
    },
    CommandSpec {
        name: "hotkey.remove",
        summary: "Remove a keyboard shortcut.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[REQUIRED_ACCELERATOR],
    },
    CommandSpec {
        name: "hotkey.reset",
        summary: "Restore one command's shortcuts, or every bindable command's.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[OPTIONAL_COMMAND],
    },
    // Kyle approved one Settings key for local automation on Nov 3. It is a
    // UI-only switch: the registry refuses Agent, Cli and Hotkey before any
    // handler or config write. The switch itself is the only caller.
    CommandSpec {
        name: "agent.set-enabled",
        summary: "Allow local scripts and AI agents to control Gimbal.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "enabled",
            kind: ArgKind::Bool,
            presence: Presence::Required,
            default: None,
        }],
    },
    // P2v: notice-only update controls. Both are System commands, so the
    // agent socket refuses them before a handler, like drive.unmount. The
    // Settings switch and Check now button are their only callers.
    CommandSpec {
        name: "updates.set-enabled",
        summary: "Check GitHub once a day for a newer release.",
        effect: Effect::System,
        undo: false,
        arguments: &[ArgSpec {
            name: "enabled",
            kind: ArgKind::Bool,
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "updates.check",
        summary: "Check for a newer release now.",
        effect: Effect::System,
        undo: false,
        arguments: &[],
    },
    // P2x: one Settings switch for `org.freedesktop.FileManager1`. Like the
    // update controls it is a System command, so the socket and CLI refuse it
    // before any handler.
    CommandSpec {
        name: "integration.set-show-in-folder",
        summary: "Open \"Show in folder\" requests in Gimbal.",
        effect: Effect::System,
        undo: false,
        arguments: &[ArgSpec {
            name: "enabled",
            kind: ArgKind::Bool,
            presence: Presence::Required,
            default: None,
        }],
    },
    // P2av: the portals switch. It writes the user's portals.conf rather than
    // config.toml, so app.rs handles it before the config change lookup.
    // Only the Settings switch may call it: an agent must never switch the
    // desktop's Open and Save dialogs.
    CommandSpec {
        name: "integration.set-file-chooser",
        summary: "Use Gimbal for the desktop's Open and Save dialogs.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[ArgSpec {
            name: "enabled",
            kind: ArgKind::Bool,
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "pins.add",
        summary: "Pin a folder.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[PATH_FROM_CURRENT_FOLDER],
    },
    CommandSpec {
        name: "pins.remove",
        summary: "Unpin a folder.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[REQUIRED_PATH],
    },
    CommandSpec {
        name: "pins.move",
        summary: "Move a pinned folder to another position.",
        effect: Effect::Settings,
        undo: false,
        arguments: &[REQUIRED_FROM, REQUIRED_TO_INDEX],
    },
    CommandSpec {
        name: "drive.mount",
        summary: "Mount a drive.",
        effect: Effect::System,
        undo: false,
        arguments: &[ArgSpec {
            name: "device",
            kind: ArgKind::Text,
            presence: Presence::Required,
            default: None,
        }],
    },
    // Kyle approved both on Nov 4. They take the same opaque device id as
    // drive.mount and stay UI-only through the command's System effect.
    CommandSpec {
        name: "drive.unmount",
        summary: "Unmount a mounted drive.",
        effect: Effect::System,
        undo: false,
        arguments: &[ArgSpec {
            name: "device",
            kind: ArgKind::Text,
            presence: Presence::Required,
            default: None,
        }],
    },
    CommandSpec {
        name: "drive.eject",
        summary: "Eject a mounted drive.",
        effect: Effect::System,
        undo: false,
        arguments: &[ArgSpec {
            name: "device",
            kind: ArgKind::Text,
            presence: Presence::Required,
            default: None,
        }],
    },
    // The file-chooser dialog's two answers. `picker.accept` reads the one
    // selected file from the dialog's own state; neither changes a file.
    CommandSpec {
        name: "picker.accept",
        summary: "Accept the dialog's selected file.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
    CommandSpec {
        name: "picker.cancel",
        summary: "Close the file-chooser dialog without a selection.",
        effect: Effect::View,
        undo: false,
        arguments: &[],
    },
];

/// Commands whose `app.rs` handler refuses every caller but `Caller::Ui`,
/// even though the registry's caller rule would let a hotkey through. The
/// shortcut editor must not offer them: a hotkey that always fails is worse
/// than no row. `updates.check` is the one no-argument command in this list;
/// the others also carry required arguments, so they are excluded twice.
const HANDLER_UI_ONLY: &[&str] = &[
    "app.install-with-manager",
    "file.open-with",
    "file.open-as-admin",
    "file.delete-as-admin",
    "file.take-ownership",
    "file.copy-as-admin",
    "file.set-default-app",
    "tab.open-as-admin",
    "tab.leave-admin",
    "updates.set-enabled",
    "updates.check",
    "integration.set-show-in-folder",
];

/// Whether a command may be the target of a keyboard shortcut: it takes no
/// required argument, a hotkey can actually run it, and it is not one of the
/// editor's own `hotkey.*` commands. Order follows the catalogue.
pub fn bindable_commands() -> Vec<&'static str> {
    COMMANDS
        .iter()
        .filter(|spec| {
            spec.arguments
                .iter()
                .all(|argument| argument.presence != Presence::Required)
                && !HANDLER_UI_ONLY.contains(&spec.name)
                // The file chooser answers only its own fixed keys and never
                // reads `[hotkeys]`, so a binding here would never fire.
                && !PICKER_COMMANDS.contains(&spec.name)
                && !spec.name.starts_with("hotkey.")
                && caller_allowed(spec.name, spec.effect, Caller::Hotkey)
        })
        .map(|spec| spec.name)
        .collect()
}

/// Whether one command is in [`bindable_commands`].
pub fn is_bindable(name: &str) -> bool {
    bindable_commands().contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive_command(name: &str) -> &'static CommandSpec {
        COMMANDS
            .iter()
            .find(|spec| spec.name == name)
            .expect("the reviewed drive command")
    }

    #[test]
    fn unmount_and_eject_are_system_commands_with_the_opaque_device_argument() {
        for name in ["drive.unmount", "drive.eject"] {
            let spec = drive_command(name);
            assert_eq!(spec.effect, Effect::System);
            assert!(!spec.undo, "{name} has no undo");
            assert_eq!(spec.arguments.len(), 1);
            let argument = &spec.arguments[0];
            assert_eq!(argument.name, "device");
            assert!(matches!(argument.kind, ArgKind::Text));
            assert!(matches!(argument.presence, Presence::Required));
            assert!(!spec.summary.is_empty());
        }
    }

    #[test]
    fn update_commands_are_system_commands_with_the_reviewed_arguments() {
        let set = drive_command("updates.set-enabled");
        assert_eq!(set.effect, Effect::System);
        assert!(!set.undo);
        assert_eq!(set.arguments.len(), 1);
        assert_eq!(set.arguments[0].name, "enabled");
        assert!(matches!(set.arguments[0].kind, ArgKind::Bool));
        assert!(matches!(set.arguments[0].presence, Presence::Required));

        let check = drive_command("updates.check");
        assert_eq!(check.effect, Effect::System);
        assert!(!check.undo);
        assert!(check.arguments.is_empty());
    }

    #[test]
    fn show_in_folder_is_a_system_command_with_a_required_bool() {
        let spec = drive_command("integration.set-show-in-folder");
        assert_eq!(spec.effect, Effect::System);
        assert!(!spec.undo);
        assert_eq!(spec.arguments.len(), 1);
        assert_eq!(spec.arguments[0].name, "enabled");
        assert!(matches!(spec.arguments[0].kind, ArgKind::Bool));
        assert!(matches!(spec.arguments[0].presence, Presence::Required));
        assert!(!spec.summary.is_empty());
    }

    #[test]
    fn file_chooser_is_a_ui_only_settings_command_with_a_required_bool() {
        let spec = drive_command("integration.set-file-chooser");
        assert_eq!(spec.effect, Effect::Settings);
        assert!(!spec.undo);
        assert_eq!(spec.arguments.len(), 1);
        assert_eq!(spec.arguments[0].name, "enabled");
        assert!(matches!(spec.arguments[0].kind, ArgKind::Bool));
        assert!(matches!(spec.arguments[0].presence, Presence::Required));
        assert!(super::super::UI_ONLY_SETTINGS_COMMANDS.contains(&spec.name));
        for caller in [Caller::Agent, Caller::Cli, Caller::Hotkey] {
            assert!(
                !caller_allowed(spec.name, spec.effect, caller),
                "{caller:?} must not switch the desktop's dialogs"
            );
        }
        assert!(caller_allowed(spec.name, spec.effect, Caller::Ui));
    }

    #[test]
    fn open_with_and_set_default_app_are_system_commands() {
        let open_with = drive_command("file.open-with");
        assert_eq!(open_with.effect, Effect::System);
        assert!(!open_with.undo);
        assert_eq!(open_with.arguments.len(), 2);
        assert_eq!(open_with.arguments[0].name, "app");
        assert!(matches!(open_with.arguments[0].kind, ArgKind::Text));
        assert!(matches!(
            open_with.arguments[0].presence,
            Presence::Optional
        ));
        assert_eq!(open_with.arguments[1].name, "paths");
        assert!(matches!(open_with.arguments[1].kind, ArgKind::Paths));
        assert!(matches!(
            open_with.arguments[1].presence,
            Presence::Context(ContextSource::Selection)
        ));

        let set_default = drive_command("file.set-default-app");
        assert_eq!(set_default.effect, Effect::System);
        assert!(!set_default.undo);
        assert_eq!(set_default.arguments.len(), 2);
        for (argument, name) in set_default.arguments.iter().zip(["app", "type"]) {
            assert_eq!(argument.name, name);
            assert!(matches!(argument.kind, ArgKind::Text));
            assert!(matches!(argument.presence, Presence::Required));
        }
    }

    #[test]
    fn administrator_tab_commands_are_system_commands() {
        let open = drive_command("tab.open-as-admin");
        assert_eq!(open.effect, Effect::System);
        assert!(!open.undo);
        assert_eq!(open.arguments.len(), 1);
        assert_eq!(open.arguments[0].name, "path");
        assert!(matches!(open.arguments[0].kind, ArgKind::Path));
        assert!(matches!(open.arguments[0].presence, Presence::Required));

        let leave = drive_command("tab.leave-admin");
        assert_eq!(leave.effect, Effect::System);
        assert!(!leave.undo);
        assert!(leave.arguments.is_empty());
        assert!(!open.summary.is_empty());
        assert!(!leave.summary.is_empty());
    }

    #[test]
    fn open_as_admin_is_a_system_command_over_the_selection() {
        let spec = drive_command("file.open-as-admin");
        assert_eq!(spec.effect, Effect::System);
        assert!(!spec.undo);
        assert_eq!(spec.arguments.len(), 1);
        let argument = &spec.arguments[0];
        assert_eq!(argument.name, "paths");
        assert!(matches!(argument.kind, ArgKind::Paths));
        assert!(matches!(
            argument.presence,
            Presence::Context(ContextSource::Selection)
        ));
        assert!(!spec.summary.is_empty());
    }

    #[test]
    fn properties_and_settings_are_ui_only_system_commands() {
        let properties = drive_command("file.properties");
        assert_eq!(properties.effect, Effect::System);
        assert!(!properties.undo);
        assert_eq!(properties.arguments.len(), 1);
        assert_eq!(properties.arguments[0].name, "paths");
        assert!(matches!(properties.arguments[0].kind, ArgKind::Paths));
        assert!(matches!(
            properties.arguments[0].presence,
            Presence::Context(ContextSource::Selection)
        ));

        let settings = drive_command("app.settings");
        assert_eq!(settings.effect, Effect::System);
        assert!(!settings.undo);
        assert!(settings.arguments.is_empty());
    }

    #[test]
    fn hidden_file_commands_are_settings_commands_with_the_reviewed_arguments() {
        let set = drive_command("view.set-hidden");
        assert_eq!(set.effect, Effect::Settings);
        assert!(!set.undo);
        assert_eq!(set.arguments.len(), 1);
        assert_eq!(set.arguments[0].name, "enabled");
        assert!(matches!(set.arguments[0].kind, ArgKind::Bool));
        assert!(matches!(set.arguments[0].presence, Presence::Required));
        assert!(!set.summary.is_empty());

        let toggle = drive_command("view.toggle-hidden");
        assert_eq!(toggle.effect, Effect::Settings);
        assert!(!toggle.undo);
        assert!(toggle.arguments.is_empty());
        assert!(!toggle.summary.is_empty());
    }

    #[test]
    fn extract_is_a_files_command_with_an_optional_destination_and_no_hotkey() {
        let spec = drive_command("file.extract");
        assert_eq!(spec.effect, Effect::Files);
        assert!(spec.undo);
        assert_eq!(spec.arguments.len(), 2);
        assert_eq!(spec.arguments[0].name, "paths");
        assert!(matches!(spec.arguments[0].kind, ArgKind::Paths));
        assert!(matches!(spec.arguments[0].presence, Presence::Required));
        assert_eq!(spec.arguments[1].name, "to");
        assert!(matches!(spec.arguments[1].kind, ArgKind::Path));
        assert!(matches!(spec.arguments[1].presence, Presence::Optional));
        assert!(!is_bindable("file.extract"));
    }

    #[test]
    fn compress_is_a_files_command_defaulting_to_zip_and_has_no_hotkey() {
        let spec = drive_command("file.compress");
        assert_eq!(spec.effect, Effect::Files);
        assert!(spec.undo);
        assert_eq!(spec.arguments.len(), 3);
        assert_eq!(spec.arguments[0].name, "paths");
        assert!(matches!(spec.arguments[0].kind, ArgKind::Paths));
        assert!(matches!(
            spec.arguments[0].presence,
            Presence::Context(ContextSource::Selection)
        ));
        assert_eq!(spec.arguments[1].name, "name");
        assert!(matches!(spec.arguments[1].kind, ArgKind::Text));
        assert!(matches!(spec.arguments[1].presence, Presence::Required));
        assert_eq!(spec.arguments[2].name, "format");
        assert!(matches!(
            spec.arguments[2].kind,
            ArgKind::Choice(COMPRESS_FORMATS)
        ));
        assert!(matches!(spec.arguments[2].presence, Presence::Optional));
        assert_eq!(spec.arguments[2].default, Some("zip"));
        assert!(!is_bindable("file.compress"));
        for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
            assert!(caller_allowed(spec.name, spec.effect, caller));
        }
    }

    #[test]
    fn view_mode_commands_are_settings_commands_and_only_the_flip_is_bindable() {
        let set = drive_command("view.set-mode");
        assert_eq!(set.effect, Effect::Settings);
        assert!(!set.undo);
        assert_eq!(set.arguments.len(), 1);
        assert_eq!(set.arguments[0].name, "mode");
        assert!(matches!(set.arguments[0].kind, ArgKind::Choice(VIEW_MODES)));
        assert!(matches!(set.arguments[0].presence, Presence::Required));
        assert!(!set.summary.is_empty());
        assert!(
            !is_bindable("view.set-mode"),
            "a required choice cannot be bound without an editor for its argument"
        );

        let toggle = drive_command("view.toggle-mode");
        assert_eq!(toggle.effect, Effect::Settings);
        assert!(!toggle.undo);
        assert!(toggle.arguments.is_empty());
        assert!(!toggle.summary.is_empty());
        assert!(is_bindable("view.toggle-mode"));
    }
}
