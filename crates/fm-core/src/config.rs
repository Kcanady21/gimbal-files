// SPDX-License-Identifier: GPL-3.0-or-later
//! The TOML config: typed settings, loading with line and column problems,
//! and one-key saves that leave the rest of the file untouched.
//!
//! The file lives at `$XDG_CONFIG_HOME/gimbal-files/config.toml`, or under
//! `~/.config` when `XDG_CONFIG_HOME` is unset or relative. `toml_edit` keeps
//! comments, key order and formatting, so a save rewrites only the changed
//! key. A file that does not parse is never written.
//!
//! `home` on [`Config`] is runtime context, not a setting: it is used to
//! expand `~`. It is never written to the file.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use toml_edit::{
    Array, ArrayOfTables, Document, DocumentMut, InlineTable, Item, Table, TableLike, Value,
};

use crate::command::{Caller, CheckedCommand, Invocation, Registry, Value as CommandValue};

pub const CONFIG_DIR: &str = "gimbal-files";
pub const CONFIG_FILE: &str = "config.toml";

pub const DEFAULT_SCALE: f64 = 1.0;
pub const DEFAULT_BASE: f64 = 1.0;
pub const DEFAULT_OPACITY: f64 = 0.85;
pub const DEFAULT_FONT: &str = "";

/// The interface scale's range, in hundredths: the single source for the
/// stepped zoom, the config check and `view.set-scale`'s argument. The top was
/// 100 until Kyle asked to double it (Nov 29, 2026).
pub const MIN_SCALE_HUNDREDTHS: i32 = 50;
pub const MAX_SCALE_HUNDREDTHS: i32 = 200;
pub const MIN_SCALE: f64 = MIN_SCALE_HUNDREDTHS as f64 / 100.0;
pub const MAX_SCALE: f64 = MAX_SCALE_HUNDREDTHS as f64 / 100.0;
pub const SCALE_STEP: f64 = 0.05;
pub const MIN_BASE: f64 = 0.50;
pub const MAX_BASE: f64 = 2.00;
pub const MIN_OPACITY: f64 = 0.0;
pub const MAX_OPACITY: f64 = 1.0;

pub const DEFAULT_LEFT_WIDTH: u32 = 348;
pub const DEFAULT_RIGHT_WIDTH: u32 = 648;
pub const MIN_LEFT_WIDTH: u32 = 300;
pub const MIN_RIGHT_WIDTH: u32 = 360;

const KNOWN_TOP_LEVEL: &[&str] = &[
    "look",
    "sidebars",
    "sections",
    "pins",
    "sort",
    "view",
    "hotkeys",
    "agent",
    "updates",
    "integration",
];

/// The config path as a pure function of `XDG_CONFIG_HOME` and the home
/// folder. A relative or missing XDG directory falls back to `~/.config`.
pub fn config_path(xdg_config_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    match xdg_config_home {
        Some(directory) if directory.is_absolute() => {
            Some(directory.join(CONFIG_DIR).join(CONFIG_FILE))
        }
        _ => home.map(|home| home.join(".config").join(CONFIG_DIR).join(CONFIG_FILE)),
    }
}

/// The config path from the process environment and `HOME`.
pub fn default_config_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = home_dir();
    config_path(xdg.as_deref(), Some(home.as_path()))
}

/// The candidate paths for the system-wide defaults file, in the order
/// `$XDG_CONFIG_DIRS` lists them. The variable is a colon-separated list;
/// with it unset (or empty) the XDG default is `/etc/xdg`. Relative entries
/// are ignored, as the XDG Base Directory specification requires.
pub fn defaults_config_paths(xdg_config_dirs: Option<&str>) -> Vec<PathBuf> {
    match xdg_config_dirs {
        Some(dirs) if !dirs.is_empty() => dirs
            .split(':')
            .filter(|dir| !dir.is_empty())
            .map(Path::new)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(CONFIG_DIR).join(CONFIG_FILE))
            .collect(),
        _ => vec![Path::new("/etc/xdg").join(CONFIG_DIR).join(CONFIG_FILE)],
    }
}

/// The first defaults file that exists, or `None`. A later entry is used
/// only when no earlier one has the file.
pub fn defaults_config_path(xdg_config_dirs: Option<&str>) -> Option<PathBuf> {
    defaults_config_paths(xdg_config_dirs)
        .into_iter()
        .find(|path| path.is_file())
}

/// The defaults file named by the process environment.
pub fn default_defaults_config_path() -> Option<PathBuf> {
    let dirs = std::env::var("XDG_CONFIG_DIRS").ok();
    defaults_config_path(dirs.as_deref())
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// The XDG folders used for the default pins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpecialFolders {
    pub desktop: Option<PathBuf>,
    pub documents: Option<PathBuf>,
    pub downloads: Option<PathBuf>,
    pub music: Option<PathBuf>,
    pub pictures: Option<PathBuf>,
    pub videos: Option<PathBuf>,
}

/// The one thin wrapper around `glib::user_special_dir`. Everything below this
/// point is a pure function of the paths it receives.
pub fn special_folders() -> SpecialFolders {
    SpecialFolders {
        desktop: glib::user_special_dir(glib::UserDirectory::Desktop),
        documents: glib::user_special_dir(glib::UserDirectory::Documents),
        downloads: glib::user_special_dir(glib::UserDirectory::Downloads),
        music: glib::user_special_dir(glib::UserDirectory::Music),
        pictures: glib::user_special_dir(glib::UserDirectory::Pictures),
        videos: glib::user_special_dir(glib::UserDirectory::Videos),
    }
}

/// The default pins: home, then the special folders that exist, in the
/// order of the brief. Duplicates are dropped.
pub fn default_pins(home: &Path, special: &SpecialFolders) -> Vec<PathBuf> {
    let mut pins = vec![normalize_path(home)];

    for folder in [
        &special.desktop,
        &special.documents,
        &special.downloads,
        &special.music,
        &special.pictures,
        &special.videos,
    ]
    .into_iter()
    .flatten()
    {
        if !folder.is_dir() {
            continue;
        }
        let path = normalize_path(folder);
        if !pins.contains(&path) {
            pins.push(path);
        }
    }

    pins
}

/// Expand a leading `~` or `~/…` against home. `~user` is not expanded.
pub fn expand_home(path: &Path, home: &Path) -> PathBuf {
    if path == Path::new("~") {
        home.to_path_buf()
    } else if let Ok(rest) = path.strip_prefix("~") {
        home.join(rest)
    } else {
        path.to_path_buf()
    }
}

/// Remove `.`, `..` and a trailing slash lexically, without touching the
/// filesystem. A `..` at the root stays at the root; in a relative path it is
/// kept.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !path.is_absolute() {
                    normalized.push("..");
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }

    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }

    normalized
}

/// Who draws the window's title bar. `Gimbal` is today's libadwaita window with
/// Gimbal's own Minimize, Maximize and Close; `Desktop` builds a plain GTK
/// window so a compositor that offers KDE's server-decoration protocol (Mango)
/// draws the bar. The compositor must be able to draw a bar for `Desktop` to
/// take effect; otherwise every window keeps Gimbal's own buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TitleBarMode {
    #[default]
    Gimbal,
    Desktop,
}

impl TitleBarMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gimbal" => Some(Self::Gimbal),
            "desktop" => Some(Self::Desktop),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gimbal => "gimbal",
            Self::Desktop => "desktop",
        }
    }
}

/// The scale and base size, opacity, font family and title-bar choice.
#[derive(Debug, Clone, PartialEq)]
pub struct Look {
    pub scale: f64,
    pub base: f64,
    pub opacity: f64,
    pub font: String,
    pub title_bar: TitleBarMode,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            scale: DEFAULT_SCALE,
            base: DEFAULT_BASE,
            opacity: DEFAULT_OPACITY,
            font: DEFAULT_FONT.to_string(),
            title_bar: TitleBarMode::Gimbal,
        }
    }
}

/// A sidebar's collapsed state and width in design px.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sidebar {
    pub collapsed: bool,
    pub width: u32,
}

/// The left and right sidebars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sidebars {
    pub left: Sidebar,
    pub right: Sidebar,
}

impl Default for Sidebars {
    fn default() -> Self {
        Self {
            left: Sidebar {
                collapsed: false,
                width: DEFAULT_LEFT_WIDTH,
            },
            right: Sidebar {
                collapsed: false,
                width: DEFAULT_RIGHT_WIDTH,
            },
        }
    }
}

impl Sidebars {
    pub fn get(&self, side: Side) -> Sidebar {
        match side {
            Side::Left => self.left,
            Side::Right => self.right,
        }
    }

    pub fn get_mut(&mut self, side: Side) -> &mut Sidebar {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }
}

/// A sidebar side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// A collapsible sidebar section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Recent,
    Devices,
    Internal,
    Remote,
}

impl Section {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "recent" => Some(Self::Recent),
            "devices" => Some(Self::Devices),
            "internal" => Some(Self::Internal),
            "remote" => Some(Self::Remote),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Devices => "devices",
            Self::Internal => "internal",
            Self::Remote => "remote",
        }
    }
}

/// Whether a section is expanded or collapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionState {
    Expanded,
    Collapsed,
}

impl SectionState {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "expanded" => Some(Self::Expanded),
            "collapsed" => Some(Self::Collapsed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Collapsed => "collapsed",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Expanded => Self::Collapsed,
            Self::Collapsed => Self::Expanded,
        }
    }
}

/// The four sections of the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sections {
    pub recent: SectionState,
    pub devices: SectionState,
    pub internal: SectionState,
    pub remote: SectionState,
}

impl Default for Sections {
    fn default() -> Self {
        Self {
            recent: SectionState::Expanded,
            devices: SectionState::Expanded,
            internal: SectionState::Expanded,
            remote: SectionState::Expanded,
        }
    }
}

impl Sections {
    pub fn get(&self, section: Section) -> SectionState {
        match section {
            Section::Recent => self.recent,
            Section::Devices => self.devices,
            Section::Internal => self.internal,
            Section::Remote => self.remote,
        }
    }

    pub fn set(&mut self, section: Section, state: SectionState) {
        match section {
            Section::Recent => self.recent = state,
            Section::Devices => self.devices = state,
            Section::Internal => self.internal = state,
            Section::Remote => self.remote = state,
        }
    }
}

/// What a sort sorts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Name,
    Modified,
    Size,
    Type,
    Created,
}

impl SortBy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "name" => Some(Self::Name),
            "modified" => Some(Self::Modified),
            "size" => Some(Self::Size),
            "type" => Some(Self::Type),
            "created" => Some(Self::Created),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Modified => "modified",
            Self::Size => "size",
            Self::Type => "type",
            Self::Created => "created",
        }
    }
}

/// The direction of a sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Ascending,
    Descending,
}

impl SortOrder {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ascending" => Some(Self::Ascending),
            "descending" => Some(Self::Descending),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ascending => "ascending",
            Self::Descending => "descending",
        }
    }
}

/// The effective sort rule for one folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortRule {
    pub by: SortBy,
    pub order: SortOrder,
    pub folders_first: bool,
}

/// One folder's sort exception.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSort {
    pub folder: PathBuf,
    pub by: SortBy,
    pub order: SortOrder,
}

/// The global sort and the folder exceptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sort {
    pub by: SortBy,
    pub order: SortOrder,
    pub folders_first: bool,
    pub folders: Vec<FolderSort>,
}

impl Default for Sort {
    fn default() -> Self {
        Self {
            by: SortBy::Name,
            order: SortOrder::Ascending,
            folders_first: true,
            folders: Vec::new(),
        }
    }
}

impl Sort {
    pub fn global(&self) -> SortRule {
        SortRule {
            by: self.by,
            order: self.order,
            folders_first: self.folders_first,
        }
    }
}

/// One hotkey: the command and its already-split `key=value` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkey {
    pub command: String,
    pub arguments: Vec<(String, String)>,
}

impl Hotkey {
    pub fn invocation(&self) -> Invocation {
        Invocation::new(self.command.clone(), self.arguments.clone())
    }
}

/// Every setting in the file, plus the runtime context used to expand paths.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub look: Look,
    pub sidebars: Sidebars,
    pub sections: Sections,
    pub pins: Vec<PathBuf>,
    pub sort: Sort,
    pub hotkeys: BTreeMap<String, Hotkey>,
    /// The local automation socket. Off unless the user's own Settings switch
    /// saved `true`; a missing or bad value is always Off.
    pub agent: Agent,
    /// The notice-only update check. On unless the user turned it off.
    pub updates: Updates,
    /// Desktop integration switches. Off unless the user turns them on.
    pub integration: Integration,
    /// Folder-listing switches. Off unless the user turns them on.
    pub view: View,
    /// Runtime context: home for `~` expansion. Not written to the file.
    pub home: PathBuf,
}

/// The local automation switch. It defaults Off for old and missing configs
/// and is changed only by the UI's `agent.set-enabled` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Agent {
    pub enabled: bool,
}

/// The daily update check. It defaults On for old and missing configs and is
/// changed only by the Settings switch (`updates.set-enabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Updates {
    pub check: bool,
}

impl Default for Updates {
    fn default() -> Self {
        Self { check: true }
    }
}

/// Desktop integration. Both switches default Off, matching the README's
/// promise that Gimbal never changes the user's defaults unless asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Integration {
    /// Answer `org.freedesktop.FileManager1` while Gimbal runs. A Settings
    /// switch, `integration.set-show-in-folder`, owns this value.
    pub show_in_folder: bool,
}

/// The split view's pane gap in design px (P2bp, Gimbal Text's M2c3
/// `split_gap`): one value for the gap between columns, between stacked tiles
/// and the split's left, right and bottom margin.
pub const MIN_SPLIT_GAP: u32 = 0;
pub const MAX_SPLIT_GAP: u32 = 48;
pub const DEFAULT_SPLIT_GAP: u32 = 16;
pub const SPLIT_GAP_STEP: u32 = 4;

/// How the shared folder models are presented. One app-wide setting, owned by
/// `view.set-mode` / `view.toggle-mode`; the file chooser follows it read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    #[default]
    Grid,
    List,
}

impl ViewMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "grid" => Some(Self::Grid),
            "list" => Some(Self::List),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grid => "grid",
            Self::List => "list",
        }
    }

    /// The mode a click on the header toggle switches to.
    pub fn toggled(self) -> Self {
        match self {
            Self::Grid => Self::List,
            Self::List => Self::Grid,
        }
    }
}

/// The folder-listing switches. Hidden files default Off; the view mode
/// defaults to the grid. Like `[integration]` and `[updates]`, this section is
/// layered from the system defaults file, so a distro like GimbalOS could ship
/// a starting value; the user's own file always wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    /// Show names that begin with `.`, dimmed. One app-wide setting owned by
    /// `view.set-hidden` / `view.toggle-hidden`.
    pub show_hidden: bool,
    /// Present the shared model chain as a grid or a list.
    pub mode: ViewMode,
    /// The split view's pane gap in design px, [`MIN_SPLIT_GAP`]–
    /// [`MAX_SPLIT_GAP`], owned by `view.split-gap-larger/smaller/reset`.
    pub split_gap: u32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            show_hidden: false,
            mode: ViewMode::default(),
            split_gap: DEFAULT_SPLIT_GAP,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        let home = home_dir();
        Self::with_defaults(&home, &special_folders())
    }
}

impl Config {
    /// The default settings for the given home and special folders.
    pub fn with_defaults(home: &Path, special: &SpecialFolders) -> Self {
        let home = normalize_path(home);
        Self {
            look: Look::default(),
            sidebars: Sidebars::default(),
            sections: Sections::default(),
            pins: default_pins(&home, special),
            sort: Sort::default(),
            hotkeys: default_hotkeys(),
            agent: Agent::default(),
            updates: Updates::default(),
            integration: Integration::default(),
            view: View::default(),
            home,
        }
    }

    /// The sort rule for one exact folder. Folder exceptions match that exact
    /// folder, never its subfolders; paths are compared after `~` expansion
    /// and lexical normalization.
    pub fn sort_for(&self, folder: &Path) -> SortRule {
        let target = normalize_path(&expand_home(folder, &self.home));

        if let Some(rule) = self
            .sort
            .folders
            .iter()
            .rev()
            .find(|rule| normalize_path(&expand_home(&rule.folder, &self.home)) == target)
        {
            SortRule {
                by: rule.by,
                order: rule.order,
                folders_first: self.sort.folders_first,
            }
        } else {
            self.sort.global()
        }
    }

    /// Whether this folder has an exception of its own. The last matching
    /// entry is the effective one, exactly as `sort_for` chooses it.
    pub fn has_folder_sort(&self, folder: &Path) -> bool {
        let target = normalize_path(&expand_home(folder, &self.home));
        self.sort
            .folders
            .iter()
            .rev()
            .any(|rule| normalize_path(&expand_home(&rule.folder, &self.home)) == target)
    }
}

/// The default hotkeys from the brief. Commands that need typed input get no
/// default yet.
pub fn default_hotkeys() -> BTreeMap<String, Hotkey> {
    let defaults = [
        ("<Control>t", "tab.new"),
        ("<Control>w", "tab.close"),
        ("<Control>n", "window.new"),
        ("<Control>q", "app.quit"),
        ("<Control>l", "nav.focus-path"),
        ("<Control>f", "search.open"),
        ("<Control>a", "selection.all"),
        ("<Control>z", "file.undo"),
        ("<Control>x", "file.cut"),
        ("<Control>c", "file.copy-to-clipboard"),
        ("<Control>v", "file.paste"),
        ("<Control>equal", "view.zoom-in"),
        ("<Control>minus", "view.zoom-out"),
        ("<Control>h", "view.toggle-hidden"),
        ("<Alt>Left", "nav.back"),
        ("<Alt>Right", "nav.forward"),
        ("<Alt>Up", "nav.up"),
        ("<Alt>Return", "file.properties"),
        ("F5", "nav.refresh"),
        ("Delete", "file.trash"),
        // P2bp, Gimbal Text's M4a defaults. Gimbal OS's Mango binds
        // Ctrl+Alt+arrows (resize the window), so `split.focus-left/right/
        // up/down` and `split.add-column` have no default key.
        ("<Control><Alt>Page_Up", "split.focus-previous"),
        ("<Control><Alt>Page_Down", "split.focus-next"),
        ("<Control><Alt><Shift>Left", "split.move-tile-left"),
        ("<Control><Alt><Shift>Right", "split.move-tile-right"),
        ("<Control><Alt><Shift>Up", "split.move-tile-up"),
        ("<Control><Alt><Shift>Down", "split.move-tile-down"),
    ];

    let mut hotkeys = BTreeMap::new();
    for (accelerator, command) in defaults {
        hotkeys.insert(
            accelerator.to_string(),
            Hotkey {
                command: command.to_string(),
                arguments: Vec::new(),
            },
        );
    }
    hotkeys
}

/// A setting the app writes. Each variant maps to one key or one list entry.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    SetScale(f64),
    SetBase(f64),
    SetOpacity(f64),
    SetFont(String),
    /// Gimbal draws the title bar and its window buttons, or the desktop does.
    SetTitleBar(TitleBarMode),
    SetSidebarCollapsed {
        side: Side,
        collapsed: bool,
    },
    SetSection {
        section: Section,
        state: SectionState,
    },
    SetSidebarWidth {
        side: Side,
        width: u32,
    },
    AddPin(PathBuf),
    RemovePin(PathBuf),
    MovePin {
        from: usize,
        to: usize,
    },
    SetSort {
        folder: Option<PathBuf>,
        by: SortBy,
        order: SortOrder,
    },
    /// Remove one folder's sort exception so it falls back to the global rule.
    ClearFolderSort {
        folder: PathBuf,
    },
    SetAgentEnabled(bool),
    /// Turn the daily signed-notice check on or off.
    SetUpdatesEnabled(bool),
    /// Answer `org.freedesktop.FileManager1` while Gimbal runs.
    SetShowInFolder(bool),
    /// Show or hide names that begin with `.` in every folder view.
    SetShowHidden(bool),
    /// Present every folder view as a grid or a list.
    SetViewMode(ViewMode),
    /// The split view's pane gap in design px.
    SetSplitGap(u32),
    /// Bind `accelerator` to a bindable command, replacing whatever it ran.
    BindHotkey {
        accelerator: String,
        command: String,
    },
    /// Unbind `accelerator`.
    RemoveHotkey {
        accelerator: String,
    },
    /// Give one bindable command its default shortcuts back.
    ResetHotkey {
        command: String,
    },
    /// Give every bindable command its default shortcuts back. Entries for
    /// commands the editor does not list stay untouched.
    ResetAllHotkeys,
}

/// What went wrong while loading the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigProblemKind {
    Parse,
    Read,
    WrongType,
    OutOfRange,
    OffStep,
    BadChoice,
    UnknownKey,
    UnknownTable,
    MissingValue,
    UnknownCommand,
    InvalidHotkeyArguments,
    EmptyAccelerator,
    RelativePin,
    /// A known section the defaults file cannot layer.
    NotLayered,
    /// A key the defaults file may not set.
    IgnoredInDefaults,
}

impl ConfigProblemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Parse => "parse error",
            Self::Read => "read error",
            Self::WrongType => "wrong type",
            Self::OutOfRange => "out of range",
            Self::OffStep => "off step",
            Self::BadChoice => "bad choice",
            Self::UnknownKey => "unknown key",
            Self::UnknownTable => "unknown table",
            Self::MissingValue => "missing value",
            Self::UnknownCommand => "unknown command",
            Self::InvalidHotkeyArguments => "invalid hotkey arguments",
            Self::EmptyAccelerator => "empty accelerator",
            Self::RelativePin => "relative pin path",
            Self::NotLayered => "not layered",
            Self::IgnoredInDefaults => "ignored in the defaults file",
        }
    }

    pub fn is_warning(self) -> bool {
        matches!(
            self,
            Self::UnknownKey | Self::UnknownTable | Self::NotLayered | Self::IgnoredInDefaults
        )
    }
}

/// One problem in the config file: where it is, which key, and what is wrong.
/// Unknown keys and tables are warnings and stay in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    pub file: PathBuf,
    pub line: usize,
    pub column: usize,
    pub key: String,
    pub kind: ConfigProblemKind,
    pub message: String,
}

impl ConfigProblem {
    fn new(
        file: &Path,
        line: usize,
        column: usize,
        key: impl Into<String>,
        kind: ConfigProblemKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            file: file.to_path_buf(),
            line,
            column,
            key: key.into(),
            kind,
            message: message.into(),
        }
    }

    pub fn is_warning(&self) -> bool {
        self.kind.is_warning()
    }
}

impl fmt::Display for ConfigProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = if self.key.is_empty() {
            "<file>"
        } else {
            &self.key
        };
        let severity = if self.is_warning() {
            "warning"
        } else {
            "error"
        };
        write!(
            f,
            "{}:{}:{}: {}: {}: {}",
            self.file.display(),
            self.line,
            self.column,
            key,
            severity,
            self.message
        )
    }
}

/// The config plus the parsed document that saves edit.
#[derive(Debug)]
pub struct ConfigFile {
    path: PathBuf,
    config: Config,
    /// `None` when the file exists but did not parse. Such a file is never
    /// written.
    document: Option<DocumentMut>,
}

impl ConfigFile {
    /// Load a config using `HOME`, GLib's special folders and the defaults
    /// file named by `XDG_CONFIG_DIRS`.
    pub fn load(path: impl AsRef<Path>) -> (Self, Vec<ConfigProblem>) {
        let home = home_dir();
        let special = special_folders();
        let defaults = default_defaults_config_path();
        Self::load_with_defaults(path.as_ref(), defaults.as_deref(), &home, &special)
    }

    /// Load a user config with explicit home and special folders, without a
    /// defaults file. Tests that are not about layering use this so they never
    /// read the real desktop settings or `/etc/xdg`.
    pub fn load_with(
        path: &Path,
        home: &Path,
        special: &SpecialFolders,
    ) -> (Self, Vec<ConfigProblem>) {
        Self::load_with_defaults(path, None, home, special)
    }

    /// Load the system-wide defaults first, then the user's file over them.
    /// A key in the user's file wins; a key only in the defaults file applies.
    /// A key in neither keeps its built-in default.
    ///
    /// Only `[integration]`, `[updates]`, `[agent]` and `[view]` are layered.
    /// The other sections are ignored in the defaults file with a problem
    /// line, because their shapes are not simple key/value pairs.
    /// `[agent] enabled` is never taken from the defaults file: the local
    /// automation socket stays the user's own choice.
    pub fn load_with_defaults(
        path: &Path,
        defaults: Option<&Path>,
        home: &Path,
        special: &SpecialFolders,
    ) -> (Self, Vec<ConfigProblem>) {
        let path = path.to_path_buf();
        let mut config = Config::with_defaults(home, special);
        let mut problems = Vec::new();

        if let Some(defaults) = defaults {
            problems.extend(read_defaults_file(defaults, &mut config));
        }

        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let file = Self {
                    path,
                    config,
                    document: Some(DocumentMut::new()),
                };
                return (file, problems);
            }
            Err(error) => {
                let problem = ConfigProblem::new(
                    &path,
                    1,
                    1,
                    "",
                    ConfigProblemKind::Read,
                    format!("could not read the file: {error}"),
                );
                let file = Self {
                    path,
                    config,
                    document: None,
                };
                problems.push(problem);
                return (file, problems);
            }
        };

        let document = match Document::parse(text.as_str()) {
            Ok(document) => document,
            Err(error) => {
                let (line, column) = error
                    .span()
                    .map(|span| line_column(&text, span.start))
                    .unwrap_or((1, 1));
                let problem = ConfigProblem::new(
                    &path,
                    line,
                    column,
                    "",
                    ConfigProblemKind::Parse,
                    error.message(),
                );
                let file = Self {
                    path,
                    config,
                    document: None,
                };
                problems.push(problem);
                return (file, problems);
            }
        };

        let mut loader = Loader {
            path: path.clone(),
            text: &text,
            home: config.home.clone(),
            problems: Vec::new(),
            defaults: false,
        };
        loader.read_document(&document, &mut config);
        loader
            .problems
            .sort_by_key(|problem| (problem.line, problem.column));

        let file = Self {
            path,
            config,
            document: Some(document.into_mut()),
        };
        problems.extend(loader.problems);
        (file, problems)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut Config {
        &mut self.config
    }

    /// False after a file that did not parse; changes are kept in memory but
    /// never saved.
    pub fn is_writable(&self) -> bool {
        self.document.is_some()
    }

    /// Update the in-memory config and the parsed document, then save. A file
    /// that did not parse is never written.
    pub fn apply(&mut self, change: Change) -> Result<(), ApplyError> {
        // A hotkey change must leave an unparsable file and its in-memory
        // config exactly as they were: the dialog reports "Can't save" and the
        // keys do not move. Other changes keep their older behavior, where the
        // in-memory value still changes but nothing is written.
        if matches!(
            change,
            Change::BindHotkey { .. }
                | Change::RemoveHotkey { .. }
                | Change::ResetHotkey { .. }
                | Change::ResetAllHotkeys
        ) && self.document.is_none()
        {
            return Err(ApplyError::Unparsable {
                path: self.path.clone(),
            });
        }

        // Clearing a folder that has no exception is a true no-op: no in-memory
        // change, no document edit and no write.
        if let Change::ClearFolderSort { folder } = &change {
            let target = normalize_path(&expand_home(folder, &self.config.home));
            let exists = self.config.sort.folders.iter().any(|rule| {
                normalize_path(&expand_home(&rule.folder, &self.config.home)) == target
            });
            if !exists {
                return Ok(());
            }
        }

        apply_to_config(&mut self.config, &change);

        let Self {
            path,
            config,
            document,
        } = self;

        let Some(document) = document.as_mut() else {
            return Err(ApplyError::Unparsable { path: path.clone() });
        };

        apply_to_document(document, &change, config);
        let text = document.to_string();
        crate::fsutil::save_atomic(path, &text).map_err(ApplyError::Io)
    }

    /// Save the automation switch without the ordinary `apply` behavior of
    /// changing the live config before the write. If the write fails, neither
    /// the in-memory value nor the parsed document changes, so a later save
    /// cannot quietly write a preference the user never got.
    pub fn apply_agent_enabled(&mut self, enabled: bool) -> Result<(), ApplyError> {
        let previous = self.config.agent.enabled;
        self.config.agent.enabled = enabled;

        let Self {
            path,
            config,
            document,
        } = self;

        let Some(existing) = document.as_ref() else {
            config.agent.enabled = previous;
            return Err(ApplyError::Unparsable { path: path.clone() });
        };

        let mut next = existing.clone();
        apply_to_document(&mut next, &Change::SetAgentEnabled(enabled), config);
        let text = next.to_string();
        match crate::fsutil::save_atomic(path, &text) {
            Ok(()) => {
                *document = Some(next);
                Ok(())
            }
            Err(error) => {
                config.agent.enabled = previous;
                Err(ApplyError::Io(error))
            }
        }
    }
}

/// Load just the typed settings and the problems, without keeping the document.
pub fn load(path: impl AsRef<Path>) -> (Config, Vec<ConfigProblem>) {
    let (file, problems) = ConfigFile::load(path);
    (file.config, problems)
}

/// A save could not happen.
#[derive(Debug)]
pub enum ApplyError {
    /// The file exists but did not parse, so nothing was written.
    Unparsable {
        path: PathBuf,
    },
    Io(io::Error),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unparsable { path } => write!(
                f,
                "not saving {}: the file does not parse as TOML",
                path.display()
            ),
            Self::Io(error) => write!(f, "could not save the config: {error}"),
        }
    }
}

impl std::error::Error for ApplyError {}

/// Turn every `Settings` command into the change it writes. Commands that need
/// the focused folder use `current_folder`.
pub fn change_for(
    command: &CheckedCommand,
    config: &Config,
    current_folder: &Path,
) -> Option<Change> {
    match command.name() {
        "look.set-title-bar" => {
            let mode = TitleBarMode::parse(choice_argument(command, "title_bar")?)?;
            Some(Change::SetTitleBar(mode))
        }
        "view.set-scale" => number_argument(command, "scale").map(Change::SetScale),
        "view.zoom-in" => stepped_scale(config.look.scale, 5).map(Change::SetScale),
        "view.zoom-out" => stepped_scale(config.look.scale, -5).map(Change::SetScale),
        "view.set-opacity" => number_argument(command, "opacity").map(Change::SetOpacity),
        "view.toggle-sidebar" => {
            let side = Side::parse(choice_argument(command, "side")?)?;
            Some(Change::SetSidebarCollapsed {
                side,
                collapsed: !config.sidebars.get(side).collapsed,
            })
        }
        "view.toggle-section" => {
            let section = Section::parse(choice_argument(command, "section")?)?;
            Some(Change::SetSection {
                section,
                state: config.sections.get(section).toggled(),
            })
        }
        "view.set-sort" => {
            let by = SortBy::parse(choice_argument(command, "by")?)?;
            let order = SortOrder::parse(choice_argument(command, "order")?)?;
            let scope = choice_argument(command, "scope").unwrap_or("folder");
            match scope {
                "global" => Some(Change::SetSort {
                    folder: None,
                    by,
                    order,
                }),
                "folder" => Some(Change::SetSort {
                    folder: Some(current_folder.to_path_buf()),
                    by,
                    order,
                }),
                _ => None,
            }
        }
        "view.clear-folder-sort" => Some(Change::ClearFolderSort {
            folder: current_folder.to_path_buf(),
        }),
        "pins.add" => command
            .get("path")
            .and_then(path_argument)
            .or_else(|| Some(current_folder.to_path_buf()))
            .map(Change::AddPin),
        "pins.remove" => command
            .get("path")
            .and_then(path_argument)
            .map(Change::RemovePin),
        "pins.move" => Some(Change::MovePin {
            from: integer_argument(command, "from")? as usize,
            to: integer_argument(command, "to")? as usize,
        }),
        "agent.set-enabled" => match command.get("enabled") {
            Some(CommandValue::Bool(enabled)) => Some(Change::SetAgentEnabled(*enabled)),
            _ => None,
        },
        "updates.set-enabled" => match command.get("enabled") {
            Some(CommandValue::Bool(enabled)) => Some(Change::SetUpdatesEnabled(*enabled)),
            _ => None,
        },
        "integration.set-show-in-folder" => match command.get("enabled") {
            Some(CommandValue::Bool(enabled)) => Some(Change::SetShowInFolder(*enabled)),
            _ => None,
        },
        "view.set-hidden" => match command.get("enabled") {
            Some(CommandValue::Bool(enabled)) => Some(Change::SetShowHidden(*enabled)),
            _ => None,
        },
        // The no-argument flip: the saved value decides the next one, so a
        // hotkey, the menu entry, the switch and the socket all agree.
        "view.toggle-hidden" => Some(Change::SetShowHidden(!config.view.show_hidden)),
        "view.set-mode" => {
            let mode = ViewMode::parse(choice_argument(command, "mode")?)?;
            Some(Change::SetViewMode(mode))
        }
        // The no-argument flip the header toggle and a hotkey use.
        "view.toggle-mode" => Some(Change::SetViewMode(config.view.mode.toggled())),
        // P2bp: Gimbal Text's pane gap. A step past either end is no change.
        "view.split-gap-larger" => {
            let next = config.view.split_gap.saturating_add(SPLIT_GAP_STEP);
            (next <= MAX_SPLIT_GAP).then_some(Change::SetSplitGap(next))
        }
        "view.split-gap-smaller" => config
            .view
            .split_gap
            .checked_sub(SPLIT_GAP_STEP)
            .filter(|next| (MIN_SPLIT_GAP..=MAX_SPLIT_GAP).contains(next))
            .map(Change::SetSplitGap),
        "view.split-gap-reset" => Some(Change::SetSplitGap(DEFAULT_SPLIT_GAP)),
        // P2as: the shortcut editor. fm-core has no GTK, so it checks the
        // bindable target and a non-empty accelerator; the dialog checks that
        // `gtk::accelerator_parse` accepts the string before it dispatches.
        "hotkey.set" => {
            let accelerator = text_argument(command, "accelerator")?;
            let target = text_argument(command, "command")?;
            if accelerator.is_empty() || !crate::command::is_bindable(target) {
                return None;
            }
            Some(Change::BindHotkey {
                accelerator: accelerator.to_string(),
                command: target.to_string(),
            })
        }
        "hotkey.remove" => {
            let accelerator = text_argument(command, "accelerator")?;
            if accelerator.is_empty() {
                return None;
            }
            Some(Change::RemoveHotkey {
                accelerator: accelerator.to_string(),
            })
        }
        "hotkey.reset" => match text_argument(command, "command") {
            Some(target) if crate::command::is_bindable(target) => Some(Change::ResetHotkey {
                command: target.to_string(),
            }),
            Some(_) => None,
            None => Some(Change::ResetAllHotkeys),
        },
        _ => None,
    }
}

fn stepped_scale(current: f64, step: i32) -> Option<f64> {
    let hundredths = (current * 100.0).round() as i32;
    let next = hundredths + step;
    if (MIN_SCALE_HUNDREDTHS..=MAX_SCALE_HUNDREDTHS).contains(&next) {
        Some(f64::from(next) / 100.0)
    } else {
        None
    }
}

fn number_argument(command: &CheckedCommand, name: &str) -> Option<f64> {
    match command.get(name) {
        Some(CommandValue::Number(number)) => Some(number.as_f64()),
        _ => None,
    }
}

fn integer_argument(command: &CheckedCommand, name: &str) -> Option<i64> {
    match command.get(name) {
        Some(CommandValue::Int(value)) => Some(*value),
        _ => None,
    }
}

fn choice_argument<'a>(command: &'a CheckedCommand, name: &str) -> Option<&'a str> {
    match command.get(name) {
        Some(CommandValue::Choice(value)) => Some(value),
        _ => None,
    }
}

fn text_argument<'a>(command: &'a CheckedCommand, name: &str) -> Option<&'a str> {
    match command.get(name) {
        Some(CommandValue::Text(value)) => Some(value),
        _ => None,
    }
}

fn path_argument(value: &CommandValue) -> Option<PathBuf> {
    match value {
        CommandValue::Path(path) => Some(path.clone()),
        _ => None,
    }
}

// -------------------------------------------------------------------------
// Loading
// -------------------------------------------------------------------------

/// Which file a loader is reading. The defaults file may only contribute the
/// four simple sections, and may never enable the automation socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    User,
    Defaults,
}

/// Read the optional system-wide defaults file into `config`. A missing file
/// is not a problem. A file that cannot be read or parsed is reported with
/// its path and otherwise ignored, so Gimbal still starts with its built-in
/// and user settings.
fn read_defaults_file(path: &Path, config: &mut Config) -> Vec<ConfigProblem> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            return vec![ConfigProblem::new(
                path,
                1,
                1,
                "",
                ConfigProblemKind::Read,
                format!("could not read the defaults file: {error}"),
            )];
        }
    };

    let document = match Document::parse(text.as_str()) {
        Ok(document) => document,
        Err(error) => {
            let (line, column) = error
                .span()
                .map(|span| line_column(&text, span.start))
                .unwrap_or((1, 1));
            return vec![ConfigProblem::new(
                path,
                line,
                column,
                "",
                ConfigProblemKind::Parse,
                error.message(),
            )];
        }
    };

    let mut loader = Loader {
        path: path.to_path_buf(),
        text: &text,
        home: config.home.clone(),
        problems: Vec::new(),
        defaults: true,
    };
    loader.read_defaults_document(&document, config);
    loader
        .problems
        .sort_by_key(|problem| (problem.line, problem.column));
    loader.problems
}

struct Loader<'a> {
    path: PathBuf,
    text: &'a str,
    home: PathBuf,
    problems: Vec<ConfigProblem>,
    /// True while reading the system-wide defaults file.
    defaults: bool,
}

impl Loader<'_> {
    fn report(
        &mut self,
        kind: ConfigProblemKind,
        key: impl Into<String>,
        span: Option<Range<usize>>,
        message: impl Into<String>,
    ) {
        let (line, column) = span
            .map(|span| line_column(self.text, span.start))
            .unwrap_or((1, 1));
        self.problems.push(ConfigProblem::new(
            &self.path, line, column, key, kind, message,
        ));
    }

    fn report_item(
        &mut self,
        kind: ConfigProblemKind,
        key: impl Into<String>,
        item: &Item,
        message: impl Into<String>,
    ) {
        self.report(kind, key, item.span(), message);
    }

    fn wrong_type(&mut self, key: impl Into<String>, item: &Item, expected: &str) {
        let found = item.type_name();
        self.report_item(
            ConfigProblemKind::WrongType,
            key,
            item,
            format!("expected {expected}, found {found}"),
        );
    }

    fn read_document(&mut self, document: &Document<&str>, config: &mut Config) {
        let root = document.as_table();

        for (key, item) in root.iter() {
            if !KNOWN_TOP_LEVEL.contains(&key) {
                self.unknown_entry(root, "", key, item);
            }
        }

        self.read_look(root, config);
        self.read_sidebars(root, config);
        self.read_sections(root, config);
        self.read_pins(root, config);
        self.read_sort(root, config);
        self.read_view(root, config, Layer::User);
        self.read_hotkeys(root, config);
        self.read_agent(root, config, Layer::User);
        self.read_updates(root, config, Layer::User);
        self.read_integration(root, config, Layer::User);
    }

    /// The defaults file version of [`Self::read_document`]. Only the four
    /// simple sections apply; everything else is reported and left alone.
    fn read_defaults_document(&mut self, document: &Document<&str>, config: &mut Config) {
        let root = document.as_table();

        for (key, item) in root.iter() {
            match key {
                "integration" => self.read_integration(root, config, Layer::Defaults),
                "updates" => self.read_updates(root, config, Layer::Defaults),
                "view" => self.read_view(root, config, Layer::Defaults),
                "agent" => self.read_agent(root, config, Layer::Defaults),
                _ if KNOWN_TOP_LEVEL.contains(&key) => {
                    self.report_item(
                        ConfigProblemKind::NotLayered,
                        key,
                        item,
                        "only [integration], [updates], [agent] and [view] are layered from the defaults file; this section is ignored",
                    );
                }
                _ => self.unknown_entry(root, "", key, item),
            }
        }
    }

    fn unknown_entry(&mut self, table: &dyn TableLike, prefix: &str, key: &str, item: &Item) {
        let kind = if is_table_like(item) || matches!(item, Item::ArrayOfTables(_)) {
            ConfigProblemKind::UnknownTable
        } else {
            ConfigProblemKind::UnknownKey
        };
        let span = table
            .key(key)
            .and_then(toml_edit::Key::span)
            .or_else(|| item.span());
        let key_path = join_key(prefix, key);
        let kept = if self.defaults {
            "ignored in the defaults file"
        } else {
            "kept in the file"
        };
        let message = if kind == ConfigProblemKind::UnknownTable {
            format!("unknown table; {kept}")
        } else {
            format!("unknown key; {kept}")
        };
        self.report(kind, key_path, span, message);
    }

    fn read_look(&mut self, root: &Table, config: &mut Config) {
        let Some(item) = root.get("look") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("look", item, "a table");
            return;
        };

        for (key, value) in table.iter() {
            if !matches!(key, "scale" | "base" | "opacity" | "font" | "title_bar") {
                self.unknown_entry(table, "look", key, value);
            }
        }

        if let Some(item) = table.get("scale")
            && let Some(value) = self.read_scale(item, "look.scale")
        {
            config.look.scale = value;
        }
        if let Some(item) = table.get("base")
            && let Some(value) = self.read_number_in_range(item, "look.base", MIN_BASE, MAX_BASE)
        {
            config.look.base = value;
        }
        if let Some(item) = table.get("opacity")
            && let Some(value) =
                self.read_number_in_range(item, "look.opacity", MIN_OPACITY, MAX_OPACITY)
        {
            config.look.opacity = value;
        }
        if let Some(item) = table.get("font")
            && let Some(value) = self.read_string(item, "look.font")
        {
            config.look.font = value;
        }
        if let Some(item) = table.get("title_bar") {
            match self.read_string(item, "look.title_bar") {
                Some(text) => match TitleBarMode::parse(&text) {
                    Some(mode) => config.look.title_bar = mode,
                    None => {
                        self.report_item(
                            ConfigProblemKind::BadChoice,
                            "look.title_bar",
                            item,
                            format!("`{text}` is not `gimbal` or `desktop`"),
                        );
                        config.look.title_bar = TitleBarMode::Gimbal;
                    }
                },
                None => config.look.title_bar = TitleBarMode::Gimbal,
            }
        }
    }

    fn read_sidebars(&mut self, root: &Table, config: &mut Config) {
        let Some(item) = root.get("sidebars") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("sidebars", item, "a table");
            return;
        };

        for (key, value) in table.iter() {
            if !matches!(key, "left" | "right") {
                self.unknown_entry(table, "sidebars", key, value);
            }
        }

        if let Some(item) = table.get("left") {
            self.read_sidebar(
                item,
                "sidebars.left",
                MIN_LEFT_WIDTH,
                &mut config.sidebars.left,
            );
        }
        if let Some(item) = table.get("right") {
            self.read_sidebar(
                item,
                "sidebars.right",
                MIN_RIGHT_WIDTH,
                &mut config.sidebars.right,
            );
        }
    }

    fn read_sidebar(&mut self, item: &Item, key: &str, minimum: u32, sidebar: &mut Sidebar) {
        let Some(table) = table_like(item) else {
            self.wrong_type(key, item, "a table");
            return;
        };

        for (child, value) in table.iter() {
            if !matches!(child, "collapsed" | "width") {
                self.unknown_entry(table, key, child, value);
            }
        }

        if let Some(item) = table.get("collapsed")
            && let Some(value) = self.read_bool(item, &format!("{key}.collapsed"))
        {
            sidebar.collapsed = value;
        }
        if let Some(item) = table.get("width")
            && let Some(value) = self.read_width(item, &format!("{key}.width"), minimum)
        {
            sidebar.width = value;
        }
    }

    fn read_sections(&mut self, root: &Table, config: &mut Config) {
        let Some(item) = root.get("sections") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("sections", item, "a table");
            return;
        };

        for (key, value) in table.iter() {
            if !matches!(key, "recent" | "devices" | "internal" | "remote") {
                self.unknown_entry(table, "sections", key, value);
            }
        }

        for section in [
            Section::Recent,
            Section::Devices,
            Section::Internal,
            Section::Remote,
        ] {
            let key = section.as_str();
            if let Some(item) = table.get(key)
                && let Some(state) = self.read_section_state(item, &join_key("sections", key))
            {
                config.sections.set(section, state);
            }
        }
    }

    fn read_pins(&mut self, root: &Table, config: &mut Config) {
        let Some(item) = root.get("pins") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("pins", item, "a table");
            return;
        };

        for (key, value) in table.iter() {
            if key != "folders" {
                self.unknown_entry(table, "pins", key, value);
            }
        }

        let Some(item) = table.get("folders") else {
            return;
        };
        let Some(array) = item.as_value().and_then(toml_edit::Value::as_array) else {
            self.wrong_type("pins.folders", item, "an array of paths");
            return;
        };

        let mut pins = Vec::new();
        for (index, value) in array.iter().enumerate() {
            let key = format!("pins.folders[{index}]");
            let Some(text) = value.as_str() else {
                self.report(
                    ConfigProblemKind::WrongType,
                    key,
                    value.span(),
                    "expected a path string",
                );
                continue;
            };
            let expanded = expand_home(Path::new(text), &self.home);
            if !expanded.is_absolute() {
                self.report(
                    ConfigProblemKind::RelativePin,
                    key,
                    value.span(),
                    format!("path `{text}` is not absolute after `~` expansion"),
                );
                continue;
            }
            pins.push(normalize_path(&expanded));
        }
        config.pins = pins;
    }

    fn read_sort(&mut self, root: &Table, config: &mut Config) {
        let Some(item) = root.get("sort") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("sort", item, "a table");
            return;
        };

        for (key, value) in table.iter() {
            if !matches!(key, "by" | "order" | "folders-first" | "folder") {
                self.unknown_entry(table, "sort", key, value);
            }
        }

        if let Some(item) = table.get("by")
            && let Some(by) = self.read_sort_by(item, "sort.by")
        {
            config.sort.by = by;
        }
        if let Some(item) = table.get("order")
            && let Some(order) = self.read_sort_order(item, "sort.order")
        {
            config.sort.order = order;
        }
        if let Some(item) = table.get("folders-first")
            && let Some(value) = self.read_bool(item, "sort.folders-first")
        {
            config.sort.folders_first = value;
        }

        let Some(item) = table.get("folder") else {
            return;
        };

        match item {
            Item::ArrayOfTables(tables) => {
                for (index, rule) in tables.iter().enumerate() {
                    self.read_folder_sort(rule, rule.span(), index, config);
                }
            }
            Item::Value(value) if value.is_array() => {
                for (index, rule) in value.as_array().unwrap().iter().enumerate() {
                    let Some(table) = rule.as_inline_table() else {
                        self.report(
                            ConfigProblemKind::WrongType,
                            format!("sort.folder[{index}]"),
                            rule.span(),
                            "expected a table",
                        );
                        continue;
                    };
                    self.read_folder_sort(table, rule.span(), index, config);
                }
            }
            _ => self.wrong_type("sort.folder", item, "an array of tables"),
        }
    }

    fn read_folder_sort(
        &mut self,
        table: &dyn TableLike,
        fallback: Option<Range<usize>>,
        index: usize,
        config: &mut Config,
    ) {
        let prefix = format!("sort.folder[{index}]");

        for (key, value) in table.iter() {
            if !matches!(key, "path" | "by" | "order") {
                self.unknown_entry(table, &prefix, key, value);
            }
        }

        let Some(path_item) = table.get("path") else {
            self.report(
                ConfigProblemKind::MissingValue,
                join_key(&prefix, "path"),
                fallback,
                "missing the folder path",
            );
            return;
        };
        let Some(text) = self.read_string(path_item, &join_key(&prefix, "path")) else {
            return;
        };
        let expanded = expand_home(Path::new(&text), &self.home);
        if !expanded.is_absolute() {
            self.report_item(
                ConfigProblemKind::RelativePin,
                join_key(&prefix, "path"),
                path_item,
                format!("path `{text}` is not absolute after `~` expansion"),
            );
            return;
        }
        let folder = normalize_path(&expanded);

        let by = table
            .get("by")
            .and_then(|item| self.read_sort_by(item, &join_key(&prefix, "by")))
            .unwrap_or(config.sort.by);
        let order = table
            .get("order")
            .and_then(|item| self.read_sort_order(item, &join_key(&prefix, "order")))
            .unwrap_or(config.sort.order);

        config.sort.folders.push(FolderSort { folder, by, order });
    }

    fn read_hotkeys(&mut self, root: &Table, config: &mut Config) {
        let Some(item) = root.get("hotkeys") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("hotkeys", item, "a table");
            return;
        };

        for (accelerator, item) in table.iter() {
            let key = format!("hotkeys.\"{accelerator}\"");
            let key_span = table.key(accelerator).and_then(toml_edit::Key::span);

            if accelerator.is_empty() {
                self.report(
                    ConfigProblemKind::EmptyAccelerator,
                    key,
                    key_span,
                    "a hotkey accelerator must not be empty",
                );
                continue;
            }

            let Some(value) = item.as_value() else {
                self.wrong_type(key, item, "a command name or an inline table");
                continue;
            };

            match value {
                toml_edit::Value::String(command) => {
                    if command.value().is_empty() {
                        config.hotkeys.remove(accelerator);
                        continue;
                    }
                    let hotkey = Hotkey {
                        command: command.value().clone(),
                        arguments: Vec::new(),
                    };
                    self.insert_hotkey(config, accelerator, hotkey, item, &key);
                }
                toml_edit::Value::InlineTable(inline) => {
                    let Some(hotkey) = self.read_inline_hotkey(inline, &key) else {
                        continue;
                    };
                    self.insert_hotkey(config, accelerator, hotkey, item, &key);
                }
                _ => self.wrong_type(key, item, "a command name or an inline table"),
            }
        }
    }

    /// `[agent] enabled = true|false`. The default is Off. The whole section
    /// must be valid before its bool applies: a wrong shape, an unknown key, a
    /// wrong type or a section that did not parse leaves it Off and keeps the
    /// existing readable diagnostics.
    ///
    /// In the defaults file the whole section is ignored. Automation is the
    /// user's own choice, even on a distro that ships defaults.
    fn read_agent(&mut self, root: &Table, config: &mut Config, layer: Layer) {
        let Some(item) = root.get("agent") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("agent", item, "a table");
            if layer == Layer::User {
                config.agent.enabled = false;
            }
            return;
        };

        let mut valid = true;
        for (key, value) in table.iter() {
            if key != "enabled" {
                self.unknown_entry(table, "agent", key, value);
                valid = false;
            }
        }

        if layer == Layer::Defaults {
            if let Some(item) = table.get("enabled") {
                self.report_item(
                    ConfigProblemKind::IgnoredInDefaults,
                    "agent.enabled",
                    item,
                    "automation stays the user's own choice; this key is ignored in the defaults file",
                );
            }
            return;
        }

        let Some(item) = table.get("enabled") else {
            if !valid {
                config.agent.enabled = false;
            }
            return;
        };
        let enabled = match self.read_bool(item, "agent.enabled") {
            Some(value) => value,
            None => {
                valid = false;
                false
            }
        };
        // Any defect anywhere in the section wins over the typed bool, even
        // when `enabled` itself came first and parsed cleanly.
        config.agent.enabled = valid && enabled;
    }

    /// `[updates] check = true|false`. The default is On. As with `[agent]`,
    /// the whole section must be valid before its bool applies: a wrong shape,
    /// unknown key or wrong type leaves the default On. A missing key keeps
    /// the value from the defaults file (or the built-in default).
    fn read_updates(&mut self, root: &Table, config: &mut Config, _layer: Layer) {
        let Some(item) = root.get("updates") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("updates", item, "a table");
            config.updates = Updates::default();
            return;
        };

        let mut valid = true;
        for (key, value) in table.iter() {
            if key != "check" {
                self.unknown_entry(table, "updates", key, value);
                valid = false;
            }
        }

        let Some(item) = table.get("check") else {
            if !valid {
                config.updates = Updates::default();
            }
            return;
        };
        let check = match self.read_bool(item, "updates.check") {
            Some(value) => value,
            None => {
                valid = false;
                true
            }
        };
        config.updates.check = if valid {
            check
        } else {
            Updates::default().check
        };
    }

    /// `[integration] show_in_folder = true|false`. The default is Off. As
    /// with `[agent]` and `[updates]`, the whole section must be valid before
    /// its bool applies. A missing key keeps the value from the defaults file
    /// (or the built-in default).
    fn read_integration(&mut self, root: &Table, config: &mut Config, _layer: Layer) {
        let Some(item) = root.get("integration") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("integration", item, "a table");
            config.integration = Integration::default();
            return;
        };

        let mut valid = true;
        for (key, value) in table.iter() {
            if key != "show_in_folder" {
                self.unknown_entry(table, "integration", key, value);
                valid = false;
            }
        }

        let Some(item) = table.get("show_in_folder") else {
            if !valid {
                config.integration = Integration::default();
            }
            return;
        };
        let show_in_folder = match self.read_bool(item, "integration.show_in_folder") {
            Some(value) => value,
            None => {
                valid = false;
                false
            }
        };
        config.integration.show_in_folder = valid && show_in_folder;
    }

    /// `[view] show_hidden = true|false`, `[view] mode = "grid"|"list"` and
    /// `[view] split_gap = 0..48` (P2bp; default 16).
    /// Hidden files default Off and the mode defaults to the grid. As with
    /// `[agent]`, `[updates]` and `[integration]`, the whole section must be
    /// valid before its values apply: a wrong shape, an unknown key or a wrong
    /// type leaves the defaults. A missing key keeps the value from the
    /// defaults file (or the built-in default). Unlike `[agent]`, this section
    /// is layered from the defaults file, so a distro like GimbalOS could
    /// ship a starting value; the user's own file wins.
    fn read_view(&mut self, root: &Table, config: &mut Config, _layer: Layer) {
        let Some(item) = root.get("view") else {
            return;
        };
        let Some(table) = table_like(item) else {
            self.wrong_type("view", item, "a table");
            config.view = View::default();
            return;
        };

        let mut valid = true;
        for (key, value) in table.iter() {
            if key != "show_hidden" && key != "mode" && key != "split_gap" {
                self.unknown_entry(table, "view", key, value);
                valid = false;
            }
        }

        let mut show_hidden = config.view.show_hidden;
        if let Some(item) = table.get("show_hidden") {
            match self.read_bool(item, "view.show_hidden") {
                Some(value) => show_hidden = value,
                None => valid = false,
            }
        }
        let mut mode = config.view.mode;
        if let Some(item) = table.get("mode") {
            match self.read_string(item, "view.mode") {
                Some(text) => match ViewMode::parse(&text) {
                    Some(value) => mode = value,
                    None => {
                        self.report_item(
                            ConfigProblemKind::BadChoice,
                            "view.mode",
                            item,
                            format!("`{text}` is not `grid` or `list`"),
                        );
                        valid = false;
                    }
                },
                None => valid = false,
            }
        }
        let mut split_gap = config.view.split_gap;
        if let Some(item) = table.get("split_gap") {
            match self.read_number_in_range(
                item,
                "view.split_gap",
                f64::from(MIN_SPLIT_GAP),
                f64::from(MAX_SPLIT_GAP),
            ) {
                Some(value) if value.fract() == 0.0 => split_gap = value as u32,
                Some(value) => {
                    self.report_item(
                        ConfigProblemKind::OutOfRange,
                        "view.split_gap",
                        item,
                        format!("value `{value}` is not a whole number of pixels"),
                    );
                    valid = false;
                }
                None => valid = false,
            }
        }
        config.view = if valid {
            View {
                show_hidden,
                mode,
                split_gap,
            }
        } else {
            View::default()
        };
    }

    fn read_inline_hotkey(&mut self, inline: &InlineTable, key: &str) -> Option<Hotkey> {
        let Some(command_value) = inline.get("command") else {
            self.report(
                ConfigProblemKind::MissingValue,
                join_key(key, "command"),
                inline.span(),
                "missing the command name",
            );
            return None;
        };

        let Some(command) = command_value.as_str() else {
            self.report(
                ConfigProblemKind::WrongType,
                join_key(key, "command"),
                inline.key("command").and_then(toml_edit::Key::span),
                "expected a command name string",
            );
            return None;
        };

        let mut arguments = Vec::new();
        for (name, value) in inline.iter() {
            if name == "command" {
                continue;
            }
            match hotkey_tokens(value) {
                Ok(tokens) => {
                    for token in tokens {
                        arguments.push((name.to_string(), token));
                    }
                }
                Err(message) => {
                    self.report(
                        ConfigProblemKind::InvalidHotkeyArguments,
                        join_key(key, name),
                        value.span(),
                        message,
                    );
                    return None;
                }
            }
        }

        Some(Hotkey {
            command: command.to_string(),
            arguments,
        })
    }

    fn insert_hotkey(
        &mut self,
        config: &mut Config,
        accelerator: &str,
        hotkey: Hotkey,
        item: &Item,
        key: &str,
    ) {
        let invocation = hotkey.invocation();
        match Registry::new().validate(Caller::Hotkey, &invocation) {
            Ok(_) => {
                config.hotkeys.insert(accelerator.to_string(), hotkey);
            }
            Err(error) => {
                let kind = match error.kind() {
                    crate::command::CommandErrorKind::UnknownCommand { .. } => {
                        ConfigProblemKind::UnknownCommand
                    }
                    _ => ConfigProblemKind::InvalidHotkeyArguments,
                };
                self.report_item(kind, key, item, error.to_string());
            }
        }
    }

    fn read_scale(&mut self, item: &Item, key: &str) -> Option<f64> {
        let value = self.read_number(item, key)?;
        let hundredths = value * 100.0;
        let rounded = hundredths.round();

        if (hundredths - rounded).abs() > 1e-6 {
            self.report_item(
                ConfigProblemKind::OffStep,
                key,
                item,
                format!("value `{value}` is off the {} step", SCALE_STEP),
            );
            return None;
        }

        let hundredths = rounded as i32;
        if !(MIN_SCALE_HUNDREDTHS..=MAX_SCALE_HUNDREDTHS).contains(&hundredths) {
            self.report_item(
                ConfigProblemKind::OutOfRange,
                key,
                item,
                format!("value `{value}` is outside {MIN_SCALE:.2}..{MAX_SCALE:.2}"),
            );
            return None;
        }
        if (hundredths - MIN_SCALE_HUNDREDTHS) % 5 != 0 {
            self.report_item(
                ConfigProblemKind::OffStep,
                key,
                item,
                format!("value `{value}` is off the {} step", SCALE_STEP),
            );
            return None;
        }

        Some(f64::from(hundredths) / 100.0)
    }

    fn read_number_in_range(
        &mut self,
        item: &Item,
        key: &str,
        minimum: f64,
        maximum: f64,
    ) -> Option<f64> {
        let value = self.read_number(item, key)?;
        if (minimum..=maximum).contains(&value) {
            Some(value)
        } else {
            self.report_item(
                ConfigProblemKind::OutOfRange,
                key,
                item,
                format!("value `{value}` is outside {minimum:.2}..{maximum:.2}"),
            );
            None
        }
    }

    fn read_number(&mut self, item: &Item, key: &str) -> Option<f64> {
        let Some(value) = item.as_value() else {
            self.wrong_type(key, item, "a number");
            return None;
        };
        match value {
            toml_edit::Value::Float(number) if number.value().is_finite() => Some(*number.value()),
            toml_edit::Value::Integer(number) => Some(*number.value() as f64),
            _ => {
                self.wrong_type(key, item, "a finite number");
                None
            }
        }
    }

    fn read_bool(&mut self, item: &Item, key: &str) -> Option<bool> {
        match item.as_value().and_then(toml_edit::Value::as_bool) {
            Some(value) => Some(value),
            None => {
                self.wrong_type(key, item, "true or false");
                None
            }
        }
    }

    fn read_string(&mut self, item: &Item, key: &str) -> Option<String> {
        match item.as_value().and_then(toml_edit::Value::as_str) {
            Some(value) => Some(value.to_string()),
            None => {
                self.wrong_type(key, item, "a string");
                None
            }
        }
    }

    fn read_width(&mut self, item: &Item, key: &str, minimum: u32) -> Option<u32> {
        let value = match item.as_value().and_then(toml_edit::Value::as_integer) {
            Some(value) => value,
            None => {
                self.wrong_type(key, item, "an integer width");
                return None;
            }
        };

        if value < i64::from(minimum) {
            self.report_item(
                ConfigProblemKind::OutOfRange,
                key,
                item,
                format!("width `{value}` is below the minimum {minimum}"),
            );
            return None;
        }
        if value > i64::from(u32::MAX) {
            self.report_item(
                ConfigProblemKind::OutOfRange,
                key,
                item,
                format!("width `{value}` is above {}", u32::MAX),
            );
            return None;
        }

        Some(value as u32)
    }

    fn read_section_state(&mut self, item: &Item, key: &str) -> Option<SectionState> {
        let text = self.read_string(item, key)?;
        match SectionState::parse(&text) {
            Some(state) => Some(state),
            None => {
                self.report_item(
                    ConfigProblemKind::BadChoice,
                    key,
                    item,
                    format!("`{text}` is not `expanded` or `collapsed`"),
                );
                None
            }
        }
    }

    fn read_sort_by(&mut self, item: &Item, key: &str) -> Option<SortBy> {
        let text = self.read_string(item, key)?;
        match SortBy::parse(&text) {
            Some(by) => Some(by),
            None => {
                self.report_item(
                    ConfigProblemKind::BadChoice,
                    key,
                    item,
                    format!("`{text}` is not `name`, `modified`, `size`, `type` or `created`"),
                );
                None
            }
        }
    }

    fn read_sort_order(&mut self, item: &Item, key: &str) -> Option<SortOrder> {
        let text = self.read_string(item, key)?;
        match SortOrder::parse(&text) {
            Some(order) => Some(order),
            None => {
                self.report_item(
                    ConfigProblemKind::BadChoice,
                    key,
                    item,
                    format!("`{text}` is not `ascending` or `descending`"),
                );
                None
            }
        }
    }
}

fn is_table_like(item: &Item) -> bool {
    match item {
        Item::Table(_) => true,
        Item::Value(value) => value.is_inline_table(),
        _ => false,
    }
}

fn table_like(item: &Item) -> Option<&dyn TableLike> {
    match item {
        Item::Table(table) => Some(table),
        Item::Value(value) => value.as_inline_table().map(|table| table as &dyn TableLike),
        _ => None,
    }
}

fn join_key(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

fn hotkey_tokens(value: &toml_edit::Value) -> Result<Vec<String>, String> {
    match value {
        toml_edit::Value::String(text) => Ok(vec![text.value().clone()]),
        toml_edit::Value::Integer(number) => Ok(vec![number.value().to_string()]),
        toml_edit::Value::Boolean(flag) => Ok(vec![flag.value().to_string()]),
        toml_edit::Value::Float(number) => Ok(vec![number.value().to_string()]),
        toml_edit::Value::Array(array) => {
            let mut tokens = Vec::new();
            for value in array.iter() {
                match value {
                    toml_edit::Value::String(text) => tokens.push(text.value().clone()),
                    toml_edit::Value::Integer(number) => tokens.push(number.value().to_string()),
                    toml_edit::Value::Boolean(flag) => tokens.push(flag.value().to_string()),
                    toml_edit::Value::Float(number) => tokens.push(number.value().to_string()),
                    _ => {
                        return Err(
                            "expected text, integer, boolean or an array of those".to_string()
                        );
                    }
                }
            }
            Ok(tokens)
        }
        _ => Err("expected text, integer, boolean or an array of those".to_string()),
    }
}

/// The one-based line and column of a byte offset.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = &text[..offset];
    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let line_start = before.rfind('\n').map(|index| index + 1).unwrap_or(0);
    let column = text[line_start..offset].chars().count() + 1;
    (line, column)
}

// -------------------------------------------------------------------------
// Applying changes
// -------------------------------------------------------------------------

fn apply_to_config(config: &mut Config, change: &Change) {
    match change {
        Change::SetScale(value) => {
            config.look.scale = round_hundredths(*value)
                .map(|hundredths| f64::from(hundredths) / 100.0)
                .unwrap_or(*value);
        }
        Change::SetBase(value) => config.look.base = *value,
        Change::SetOpacity(value) => config.look.opacity = *value,
        Change::SetFont(font) => config.look.font = font.clone(),
        Change::SetTitleBar(mode) => config.look.title_bar = *mode,
        Change::SetSidebarCollapsed { side, collapsed } => {
            config.sidebars.get_mut(*side).collapsed = *collapsed;
        }
        Change::SetSection { section, state } => config.sections.set(*section, *state),
        Change::SetSidebarWidth { side, width } => {
            config.sidebars.get_mut(*side).width = *width;
        }
        Change::AddPin(path) => {
            let path = normalize_path(&expand_home(path, &config.home));
            if !config.pins.contains(&path) {
                config.pins.push(path);
            }
        }
        Change::RemovePin(path) => {
            let path = normalize_path(&expand_home(path, &config.home));
            if let Some(index) = config.pins.iter().position(|pin| pin == &path) {
                config.pins.remove(index);
            }
        }
        Change::MovePin { from, to } => {
            if *from < config.pins.len() && *to < config.pins.len() {
                let pin = config.pins.remove(*from);
                config.pins.insert(*to, pin);
            }
        }
        Change::SetSort { folder, by, order } => {
            match folder {
                None => {
                    config.sort.by = *by;
                    config.sort.order = *order;
                }
                Some(folder) => {
                    let folder = normalize_path(&expand_home(folder, &config.home));
                    if let Some(rule) = config.sort.folders.iter_mut().rev().find(|rule| {
                        normalize_path(&expand_home(&rule.folder, &config.home)) == folder
                    }) {
                        rule.by = *by;
                        rule.order = *order;
                    } else {
                        config.sort.folders.push(FolderSort {
                            folder,
                            by: *by,
                            order: *order,
                        });
                    }
                }
            }
        }
        Change::ClearFolderSort { folder } => {
            let target = normalize_path(&expand_home(folder, &config.home));
            if let Some(index) = config.sort.folders.iter().rposition(|rule| {
                normalize_path(&expand_home(&rule.folder, &config.home)) == target
            }) {
                config.sort.folders.remove(index);
            }
        }
        Change::SetAgentEnabled(enabled) => config.agent.enabled = *enabled,
        Change::SetUpdatesEnabled(enabled) => config.updates.check = *enabled,
        Change::SetShowInFolder(enabled) => config.integration.show_in_folder = *enabled,
        Change::SetShowHidden(show) => config.view.show_hidden = *show,
        Change::SetViewMode(mode) => config.view.mode = *mode,
        Change::SetSplitGap(gap) => {
            config.view.split_gap = (*gap).clamp(MIN_SPLIT_GAP, MAX_SPLIT_GAP);
        }
        Change::BindHotkey {
            accelerator,
            command,
        } => {
            config.hotkeys.insert(
                accelerator.clone(),
                Hotkey {
                    command: command.clone(),
                    arguments: Vec::new(),
                },
            );
        }
        Change::RemoveHotkey { accelerator } => {
            config.hotkeys.remove(accelerator);
        }
        Change::ResetHotkey { command } => reset_hotkey(config, command),
        Change::ResetAllHotkeys => {
            for command in crate::command::bindable_commands() {
                reset_hotkey(config, command);
            }
        }
    }
}

/// Give one command its defaults back in the merged map. A key the command
/// took from another default falls back to that default; a key it took from
/// nowhere is removed. Then the command's own default keys are restored, which
/// is what hands a stolen default key back to its command.
fn reset_hotkey(config: &mut Config, command: &str) {
    let defaults = default_hotkeys();
    let taken: Vec<String> = config
        .hotkeys
        .iter()
        .filter(|(_, hotkey)| hotkey.command == command)
        .map(|(accelerator, _)| accelerator.clone())
        .collect();

    for accelerator in taken {
        match defaults.get(&accelerator) {
            Some(default) => {
                config.hotkeys.insert(accelerator, default.clone());
            }
            None => {
                config.hotkeys.remove(&accelerator);
            }
        }
    }

    for (accelerator, default) in &defaults {
        if default.command == command {
            config.hotkeys.insert(accelerator.clone(), default.clone());
        }
    }
}

fn round_hundredths(value: f64) -> Option<i32> {
    if !value.is_finite() {
        return None;
    }
    let hundredths = value * 100.0;
    let rounded = hundredths.round();
    if (hundredths - rounded).abs() <= 1e-6 {
        Some(rounded as i32)
    } else {
        None
    }
}

fn apply_to_document(document: &mut DocumentMut, change: &Change, config: &Config) {
    match change {
        Change::SetScale(value) => {
            let value = round_hundredths(*value)
                .map(|hundredths| f64::from(hundredths) / 100.0)
                .unwrap_or(*value);
            set_root_value(document, "look", "scale", Value::from(value));
        }
        Change::SetBase(value) => set_root_value(document, "look", "base", Value::from(*value)),
        Change::SetOpacity(value) => {
            set_root_value(document, "look", "opacity", Value::from(*value));
        }
        Change::SetFont(font) => {
            set_root_value(document, "look", "font", Value::from(font.clone()));
        }
        Change::SetTitleBar(mode) => {
            set_root_value(document, "look", "title_bar", Value::from(mode.as_str()));
        }
        Change::SetSidebarCollapsed { side, collapsed } => {
            set_side_value(document, *side, "collapsed", Value::from(*collapsed));
        }
        Change::SetSidebarWidth { side, width } => {
            set_side_value(document, *side, "width", Value::from(i64::from(*width)));
        }
        Change::SetSection { section, state } => {
            set_root_value(
                document,
                "sections",
                section.as_str(),
                Value::from(state.as_str()),
            );
        }
        // With no pin list in the file yet, the in-memory list (the defaults
        // plus this change, already applied) is written whole. Writing only
        // the one change would replace the defaults with a single pin on the
        // next load (found in P2i).
        Change::AddPin(_) | Change::RemovePin(_) | Change::MovePin { .. }
            if !has_pins_array(document) =>
        {
            let array = pins_array(document);
            for pin in &config.pins {
                array.push(Value::from(path_string(pin)));
            }
        }
        Change::AddPin(path) => {
            let target = normalize_path(&expand_home(path, &config.home));
            let array = pins_array(document);
            if !array_has_pin(array, &config.home, &target) {
                array.push(Value::from(path_string(path)));
            }
        }
        Change::RemovePin(path) => {
            let target = normalize_path(&expand_home(path, &config.home));
            let array = pins_array(document);
            if let Some(index) = pin_index(array, &config.home, &target) {
                array.remove(index);
            }
        }
        Change::MovePin { from, to } => {
            let array = pins_array(document);
            if *from < array.len() && *to < array.len() {
                let pin = array.remove(*from);
                array.insert_formatted(*to, pin);
            }
        }
        Change::SetSort { folder, by, order } => {
            let sort = ensure_table(document, "sort");
            // A folder rule leaves the global sort alone.
            let Some(folder) = folder else {
                set_table_value(sort, "by", Value::from(by.as_str()));
                set_table_value(sort, "order", Value::from(order.as_str()));
                return;
            };
            let target = normalize_path(&expand_home(folder, &config.home));
            let name = path_string(&target);

            let item = sort
                .get_mut("folder")
                .filter(|item| matches!(item, Item::ArrayOfTables(_)) || is_table_array(item));
            let Some(item) = item else {
                let mut tables = ArrayOfTables::new();
                tables.push(folder_sort_table(&name, *by, *order));
                sort.insert("folder", Item::ArrayOfTables(tables));
                return;
            };

            match item {
                Item::ArrayOfTables(tables) => {
                    let existing = tables.iter_mut().find(|table| {
                        table
                            .get("path")
                            .and_then(Item::as_value)
                            .and_then(toml_edit::Value::as_str)
                            .map(|text| {
                                normalize_path(&expand_home(Path::new(text), &config.home))
                                    == target
                            })
                            .unwrap_or(false)
                    });
                    if let Some(table) = existing {
                        set_table_value(table, "by", Value::from(by.as_str()));
                        set_table_value(table, "order", Value::from(order.as_str()));
                    } else {
                        tables.push(folder_sort_table(&name, *by, *order));
                    }
                }
                Item::Value(value) => {
                    let array = value.as_array_mut().expect("filtered to an array");
                    let existing = array.iter_mut().find_map(|value| {
                        let table = value.as_inline_table_mut()?;
                        let text = table.get("path")?.as_str()?;
                        (normalize_path(&expand_home(Path::new(text), &config.home)) == target)
                            .then_some(table)
                    });
                    if let Some(table) = existing {
                        set_inline_value(table, "by", Value::from(by.as_str()));
                        set_inline_value(table, "order", Value::from(order.as_str()));
                    } else {
                        array.push(Value::InlineTable(folder_sort_inline(&name, *by, *order)));
                    }
                }
                _ => {}
            }
        }
        Change::ClearFolderSort { folder } => {
            let target = normalize_path(&expand_home(folder, &config.home));
            let sort = ensure_table(document, "sort");
            let Some(item) = sort.get_mut("folder") else {
                return;
            };
            match item {
                Item::ArrayOfTables(tables) => {
                    let index = (0..tables.len()).rev().find(|index| {
                        tables
                            .get(*index)
                            .and_then(|table| table.get("path"))
                            .and_then(Item::as_value)
                            .and_then(toml_edit::Value::as_str)
                            .map(|text| {
                                normalize_path(&expand_home(Path::new(text), &config.home))
                                    == target
                            })
                            .unwrap_or(false)
                    });
                    if let Some(index) = index {
                        tables.remove(index);
                    }
                }
                Item::Value(value) => {
                    let Some(array) = value.as_array_mut() else {
                        return;
                    };
                    let index = (0..array.len()).rev().find(|index| {
                        array
                            .get(*index)
                            .and_then(toml_edit::Value::as_inline_table)
                            .and_then(|table| table.get("path"))
                            .and_then(toml_edit::Value::as_str)
                            .map(|text| {
                                normalize_path(&expand_home(Path::new(text), &config.home))
                                    == target
                            })
                            .unwrap_or(false)
                    });
                    if let Some(index) = index {
                        array.remove(index);
                    }
                }
                _ => {}
            }
        }
        Change::SetAgentEnabled(enabled) => {
            set_root_value(document, "agent", "enabled", Value::from(*enabled));
        }
        Change::SetUpdatesEnabled(enabled) => {
            set_root_value(document, "updates", "check", Value::from(*enabled));
        }
        Change::SetShowInFolder(enabled) => {
            set_root_value(
                document,
                "integration",
                "show_in_folder",
                Value::from(*enabled),
            );
        }
        Change::SetShowHidden(show) => {
            set_root_value(document, "view", "show_hidden", Value::from(*show));
        }
        Change::SetViewMode(mode) => {
            set_root_value(document, "view", "mode", Value::from(mode.as_str()));
        }
        Change::SetSplitGap(gap) => {
            let gap = (*gap).clamp(MIN_SPLIT_GAP, MAX_SPLIT_GAP);
            set_root_value(document, "view", "split_gap", Value::from(i64::from(gap)));
        }
        Change::BindHotkey {
            accelerator,
            command,
        } => {
            let defaults = default_hotkeys();
            // A key that already defaults to this command needs no entry.
            if defaults
                .get(accelerator)
                .is_some_and(|default| default.command == *command)
            {
                if let Some(table) = hotkeys_document_table(document) {
                    table.remove(accelerator);
                }
            } else {
                let table = ensure_table(document, "hotkeys");
                set_table_value(table, accelerator, Value::from(command.clone()));
            }
        }
        Change::RemoveHotkey { accelerator } => {
            let defaults = default_hotkeys();
            if defaults.contains_key(accelerator) {
                let table = ensure_table(document, "hotkeys");
                set_table_value(table, accelerator, Value::from(""));
            } else if let Some(table) = hotkeys_document_table(document) {
                table.remove(accelerator);
            }
        }
        Change::ResetHotkey { command } => {
            let defaults = default_hotkeys();
            reset_hotkey_document(document, |entry, accelerator| {
                entry == Some(command.as_str())
                    || defaults
                        .get(accelerator)
                        .is_some_and(|default| default.command.as_str() == command.as_str())
            });
        }
        Change::ResetAllHotkeys => {
            let bindable = crate::command::bindable_commands();
            let defaults = default_hotkeys();
            reset_hotkey_document(document, |entry, accelerator| {
                entry.is_some_and(|command| bindable.contains(&command))
                    || defaults
                        .get(accelerator)
                        .is_some_and(|default| bindable.contains(&default.command.as_str()))
            });
        }
    }
}

/// The `[hotkeys]` table as a mutable `Table`, converting an inline table the
/// first time the editor writes. `None` when there is no table to edit.
fn hotkeys_document_table(document: &mut DocumentMut) -> Option<&mut Table> {
    let root = document.as_table_mut();
    let convert = matches!(
        root.get("hotkeys"),
        Some(Item::Value(value)) if value.is_inline_table()
    );
    if convert {
        let table = match root.remove("hotkeys") {
            Some(Item::Value(mut value)) => std::mem::take(
                value
                    .as_inline_table_mut()
                    .expect("checked as an inline table"),
            )
            .into_table(),
            _ => return None,
        };
        root.insert("hotkeys", Item::Table(table));
    }
    root.get_mut("hotkeys").and_then(Item::as_table_mut)
}

/// The command an entry binds, or `None` for `""` and for a malformed inline
/// table. Used only to decide which entries an editor operation owns.
fn hotkey_document_command(item: &Item) -> Option<&str> {
    let value = item.as_value()?;
    if let Some(text) = value.as_str() {
        return (!text.is_empty()).then_some(text);
    }
    value
        .as_inline_table()?
        .get("command")?
        .as_str()
        .filter(|command| !command.is_empty())
}

/// Remove every `[hotkeys]` entry the predicate owns.
fn reset_hotkey_document(document: &mut DocumentMut, owned: impl Fn(Option<&str>, &str) -> bool) {
    let Some(table) = hotkeys_document_table(document) else {
        return;
    };
    let remove: Vec<String> = table
        .iter()
        .filter(|(accelerator, item)| owned(hotkey_document_command(item), accelerator))
        .map(|(accelerator, _)| accelerator.to_string())
        .collect();
    for accelerator in remove {
        table.remove(&accelerator);
    }
}

fn is_table_array(item: &Item) -> bool {
    item.as_value().is_some_and(toml_edit::Value::is_array)
}

fn folder_sort_table(path: &str, by: SortBy, order: SortOrder) -> Table {
    let mut table = Table::new();
    table.insert("path", Item::Value(Value::from(path)));
    table.insert("by", Item::Value(Value::from(by.as_str())));
    table.insert("order", Item::Value(Value::from(order.as_str())));
    table
}

fn folder_sort_inline(path: &str, by: SortBy, order: SortOrder) -> InlineTable {
    let mut table = InlineTable::new();
    table.insert("path", Value::from(path));
    table.insert("by", Value::from(by.as_str()));
    table.insert("order", Value::from(order.as_str()));
    table
}

fn set_root_value(document: &mut DocumentMut, table: &str, key: &str, value: Value) {
    let root = document.as_table_mut();
    match root.get_mut(table) {
        Some(Item::Table(table)) => set_table_value(table, key, value),
        Some(Item::Value(existing)) if existing.is_inline_table() => {
            set_inline_value(existing.as_inline_table_mut().unwrap(), key, value);
        }
        _ => {
            let mut table_value = Table::new();
            set_table_value(&mut table_value, key, value);
            root.insert(table, Item::Table(table_value));
        }
    }
}

fn ensure_table<'a>(document: &'a mut DocumentMut, name: &str) -> &'a mut Table {
    let root = document.as_table_mut();

    let replace = match root.get(name) {
        Some(Item::Table(_)) => false,
        Some(Item::Value(value)) if value.is_inline_table() => true,
        _ => true,
    };

    if replace {
        let table = match root.remove(name) {
            Some(Item::Value(mut value)) if value.is_inline_table() => {
                std::mem::take(value.as_inline_table_mut().unwrap()).into_table()
            }
            _ => Table::new(),
        };
        root.insert(name, Item::Table(table));
    }

    root.get_mut(name).unwrap().as_table_mut().unwrap()
}

fn set_table_value(table: &mut Table, key: &str, mut value: Value) {
    if let Some(item) = table.get_mut(key) {
        if let Some(old) = item.as_value() {
            *value.decor_mut() = old.decor().clone();
        }
        *item = Item::Value(value);
    } else {
        table.insert(key, Item::Value(value));
    }
}

fn set_inline_value(table: &mut InlineTable, key: &str, mut value: Value) {
    let decor = table.get(key).map(|old| old.decor().clone());
    let key_format = table.key(key).cloned();

    if let Some(decor) = decor {
        *value.decor_mut() = decor;
    }

    match key_format {
        Some(key) => {
            table.insert_formatted(&key, value);
        }
        None => {
            table.insert(key, value);
        }
    }
}

fn set_side_value(document: &mut DocumentMut, side: Side, key: &str, value: Value) {
    let sidebars = ensure_table(document, "sidebars");
    let name = side.as_str();

    let valid = sidebars.get(name).is_some_and(is_table_like);
    if !valid {
        sidebars.insert(name, Item::Value(Value::InlineTable(InlineTable::new())));
    }

    match sidebars.get_mut(name).unwrap() {
        Item::Table(table) => set_table_value(table, key, value),
        Item::Value(existing) => {
            if let Some(table) = existing.as_inline_table_mut() {
                set_inline_value(table, key, value);
            }
        }
        _ => {}
    }
}

fn has_pins_array(document: &DocumentMut) -> bool {
    document
        .get("pins")
        .and_then(|pins| pins.get("folders"))
        .and_then(Item::as_value)
        .is_some_and(toml_edit::Value::is_array)
}

fn pins_array(document: &mut DocumentMut) -> &mut Array {
    let pins = ensure_table(document, "pins");
    let valid = pins
        .get("folders")
        .and_then(Item::as_value)
        .is_some_and(toml_edit::Value::is_array);

    if !valid {
        pins.insert("folders", Item::Value(Value::Array(Array::new())));
    }

    pins.get_mut("folders")
        .unwrap()
        .as_value_mut()
        .unwrap()
        .as_array_mut()
        .unwrap()
}

fn array_has_pin(array: &Array, home: &Path, target: &Path) -> bool {
    pin_index(array, home, target).is_some()
}

fn pin_index(array: &Array, home: &Path, target: &Path) -> Option<usize> {
    array.iter().position(|value| {
        value
            .as_str()
            .map(|text| normalize_path(&expand_home(Path::new(text), home)) == target)
            .unwrap_or(false)
    })
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = Path::new("/tmp").join(format!(
                "gimbal-p2c-{tag}-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn write(&self, name: &str, contents: &str) -> PathBuf {
            let path = self.path.join(name);
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn default_config(home: &Path) -> Config {
        Config::with_defaults(home, &SpecialFolders::default())
    }

    fn check(_name: &str, tokens: &[&str]) -> CheckedCommand {
        let tokens: Vec<String> = tokens.iter().map(|token| token.to_string()).collect();
        let invocation = Invocation::parse(&tokens).unwrap();
        Registry::new()
            .validate(Caller::Ui, &invocation)
            .expect("the test's command should validate")
    }

    // ---------------------------------------------------------------------
    // Path and defaults
    // ---------------------------------------------------------------------

    #[test]
    fn config_path_is_a_pure_function_of_xdg_config_home_and_home() {
        let home = Path::new("/home/kyle");
        assert_eq!(
            config_path(Some(Path::new("/tmp/xdg")), Some(home)),
            Some(PathBuf::from("/tmp/xdg/gimbal-files/config.toml"))
        );
        assert_eq!(
            config_path(Some(Path::new("relative")), Some(home)),
            Some(PathBuf::from("/home/kyle/.config/gimbal-files/config.toml"))
        );
        assert_eq!(
            config_path(None, Some(home)),
            Some(PathBuf::from("/home/kyle/.config/gimbal-files/config.toml"))
        );
        assert_eq!(config_path(Some(Path::new("relative")), None), None);
        assert_eq!(config_path(None, None), None);
    }

    #[test]
    fn every_default_matches_the_brief() {
        let home = Path::new("/home/kyle");
        let config = default_config(home);

        assert_eq!(config.look.scale, 1.0);
        assert_eq!(config.look.base, 1.0);
        assert_eq!(config.look.opacity, 0.85);
        assert_eq!(config.look.font, "");
        assert_eq!(config.look.title_bar, TitleBarMode::Gimbal);
        assert_eq!(
            config.sidebars,
            Sidebars {
                left: Sidebar {
                    collapsed: false,
                    width: 348
                },
                right: Sidebar {
                    collapsed: false,
                    width: 648
                }
            }
        );
        assert_eq!(
            config.sections,
            Sections {
                recent: SectionState::Expanded,
                devices: SectionState::Expanded,
                internal: SectionState::Expanded,
                remote: SectionState::Expanded
            }
        );
        assert_eq!(config.pins, vec![PathBuf::from("/home/kyle")]);
        assert_eq!(config.sort.by, SortBy::Name);
        assert_eq!(config.sort.order, SortOrder::Ascending);
        assert!(config.sort.folders_first);
        assert!(config.sort.folders.is_empty());
        assert!(!config.view.show_hidden);
        assert_eq!(config.view.split_gap, DEFAULT_SPLIT_GAP);
        assert_eq!(config.hotkeys.len(), 26);
        assert_eq!(config.home, PathBuf::from("/home/kyle"));

        let expected = [
            ("<Control>t", "tab.new"),
            ("<Control>w", "tab.close"),
            ("<Control>n", "window.new"),
            ("<Control>q", "app.quit"),
            ("<Control>l", "nav.focus-path"),
            ("<Control>f", "search.open"),
            ("<Control>a", "selection.all"),
            ("<Control>z", "file.undo"),
            ("<Control>equal", "view.zoom-in"),
            ("<Control>minus", "view.zoom-out"),
            ("<Control>h", "view.toggle-hidden"),
            ("<Alt>Left", "nav.back"),
            ("<Alt>Right", "nav.forward"),
            ("<Alt>Up", "nav.up"),
            ("<Alt>Return", "file.properties"),
            ("F5", "nav.refresh"),
            ("Delete", "file.trash"),
            ("<Control><Alt>Page_Up", "split.focus-previous"),
            ("<Control><Alt>Page_Down", "split.focus-next"),
            ("<Control><Alt><Shift>Left", "split.move-tile-left"),
            ("<Control><Alt><Shift>Right", "split.move-tile-right"),
            ("<Control><Alt><Shift>Up", "split.move-tile-up"),
            ("<Control><Alt><Shift>Down", "split.move-tile-down"),
        ];
        for (accelerator, command) in expected {
            assert_eq!(config.hotkeys[accelerator].command, command);
            assert!(config.hotkeys[accelerator].arguments.is_empty());
        }
    }

    #[test]
    fn default_pins_include_home_then_only_existing_special_folders() {
        let temp = TempDir::new("default-pins");
        let home = temp.path();
        for folder in ["Desktop", "Documents", "Music", "Videos"] {
            fs::create_dir_all(home.join(folder)).unwrap();
        }

        let special = SpecialFolders {
            desktop: Some(home.join("Desktop")),
            documents: Some(home.join("Documents")),
            downloads: Some(home.join("Downloads")),
            music: Some(home.join("Music")),
            pictures: None,
            videos: Some(home.join("Videos")),
        };

        assert_eq!(
            default_pins(home, &special),
            vec![
                normalize_path(home),
                normalize_path(&home.join("Desktop")),
                normalize_path(&home.join("Documents")),
                normalize_path(&home.join("Music")),
                normalize_path(&home.join("Videos")),
            ]
        );

        let mut duplicate = special;
        duplicate.documents = Some(home.to_path_buf());
        let pins = default_pins(home, &duplicate);
        assert_eq!(pins.iter().filter(|pin| *pin == home).count(), 1);
    }

    #[test]
    fn sort_for_expands_home_and_normalizes_dot_dot_and_trailing_slashes() {
        let temp = TempDir::new("sort-for");
        let home = temp.path();
        let config_text = r#"
[sort]
by = "name"
order = "ascending"
folders-first = true

[[sort.folder]]
path = "~/Documents//../Downloads/"
by = "modified"
order = "descending"
"#;
        let path = temp.write("config.toml", config_text);
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");

        let rule = file.config().sort_for(&home.join("Downloads"));
        assert_eq!(
            rule,
            SortRule {
                by: SortBy::Modified,
                order: SortOrder::Descending,
                folders_first: true
            }
        );

        let trailing = file
            .config()
            .sort_for(Path::new(&format!("{}/Downloads/", home.display())));
        assert_eq!(trailing, rule);

        let subfolder = file.config().sort_for(&home.join("Downloads/inner"));
        assert_eq!(subfolder.by, SortBy::Name);
        assert_eq!(subfolder.order, SortOrder::Ascending);
    }

    // ---------------------------------------------------------------------
    // Problems
    // ---------------------------------------------------------------------

    #[test]
    fn every_problem_kind_reports_its_line_and_column() {
        let temp = TempDir::new("problems");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"[look]
scale = 0.57
base = 3.0
font = 12

[sections]
recent = "open"

[pins]
folders = ["relative"]

[sort]
by = "sideways"

[[sort.folder]]
path = "~/Downloads"
by = "biggest"

[hotkeys]
"" = "tab.new"
"<Control>x" = "no.such-command"
"<Control>y" = { command = "tab.focus", index = -1 }

[mystery]
answer = 42

[look.extra]
value = 1
"#,
        );

        let (_file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        let expected = [
            ("look.scale", 2, 9, ConfigProblemKind::OffStep),
            ("look.base", 3, 8, ConfigProblemKind::OutOfRange),
            ("look.font", 4, 8, ConfigProblemKind::WrongType),
            ("sections.recent", 7, 10, ConfigProblemKind::BadChoice),
            ("pins.folders[0]", 10, 12, ConfigProblemKind::RelativePin),
            ("sort.by", 13, 6, ConfigProblemKind::BadChoice),
            ("sort.folder[0].by", 17, 6, ConfigProblemKind::BadChoice),
            ("hotkeys.\"\"", 20, 1, ConfigProblemKind::EmptyAccelerator),
            (
                "hotkeys.\"<Control>x\"",
                21,
                16,
                ConfigProblemKind::UnknownCommand,
            ),
            (
                "hotkeys.\"<Control>y\"",
                22,
                16,
                ConfigProblemKind::InvalidHotkeyArguments,
            ),
            ("mystery", 24, 2, ConfigProblemKind::UnknownTable),
            ("look.extra", 27, 7, ConfigProblemKind::UnknownTable),
        ];

        for (key, line, column, kind) in expected {
            let problem = problems
                .iter()
                .find(|problem| problem.key == key && problem.kind == kind)
                .unwrap_or_else(|| panic!("missing problem {key} {kind:?}: {problems:#?}"));
            assert_eq!(
                (problem.line, problem.column),
                (line, column),
                "wrong position for {key}: {problem}"
            );
        }

        assert!(problems.iter().all(|problem| {
            problem.is_warning()
                == matches!(
                    problem.kind,
                    ConfigProblemKind::UnknownKey | ConfigProblemKind::UnknownTable
                )
        }));
    }

    #[test]
    fn an_unparsable_file_reports_one_problem_with_a_position() {
        let temp = TempDir::new("parse");
        let home = temp.path();
        let path = temp.write("config.toml", "[look\nscale = 1.0\n");

        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].kind, ConfigProblemKind::Parse);
        assert_eq!((problems[0].line, problems[0].column), (1, 6));
        assert!(!file.is_writable());
    }

    #[test]
    fn an_unknown_key_is_a_warning_with_its_position() {
        let temp = TempDir::new("unknown-key");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\nscale = 1.0\nmystery = 1\n");

        let (_file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        let problem = problems
            .iter()
            .find(|problem| problem.key == "look.mystery")
            .expect("the unknown key should be reported");
        assert_eq!(problem.kind, ConfigProblemKind::UnknownKey);
        assert_eq!((problem.line, problem.column), (3, 1));
        assert!(problem.is_warning());
    }

    #[test]
    fn a_read_error_reports_the_file_and_position() {
        let temp = TempDir::new("read-error");
        let home = temp.path();
        let path = home.join("config.toml");
        fs::create_dir_all(&path).unwrap();

        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].kind, ConfigProblemKind::Read);
        assert_eq!((problems[0].line, problems[0].column), (1, 1));
        assert!(!file.is_writable());
    }

    #[test]
    fn a_bad_value_falls_back_and_the_good_values_still_load() {
        let temp = TempDir::new("fallback");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"[look]
scale = 0.57
base = 1.25
opacity = 0.7
font = "Inter"

[sidebars]
left = { collapsed = true, width = 250 }
right = { collapsed = true, width = 700 }
"#,
        );

        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        let config = file.config();

        assert_eq!(config.look.scale, DEFAULT_SCALE);
        assert_eq!(config.look.base, 1.25);
        assert_eq!(config.look.opacity, 0.7);
        assert_eq!(config.look.font, "Inter");
        assert!(config.sidebars.left.collapsed);
        assert_eq!(config.sidebars.left.width, DEFAULT_LEFT_WIDTH);
        assert!(config.sidebars.right.collapsed);
        assert_eq!(config.sidebars.right.width, 700);

        assert!(problems.iter().any(|problem| problem.key == "look.scale"));
        assert!(
            problems
                .iter()
                .any(|problem| problem.key == "sidebars.left.width")
        );
    }

    #[test]
    fn unknown_keys_and_tables_are_warnings_and_stay_in_the_file() {
        let temp = TempDir::new("warnings");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "[look]\nscale = 1.0\nmystery = 1\n\n[surprise]\nx = 1\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        assert_eq!(
            problems
                .iter()
                .filter(|problem| problem.is_warning())
                .count(),
            2
        );
        file.apply(Change::SetScale(0.95)).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("mystery = 1"));
        assert!(saved.contains("[surprise]\nx = 1"));
    }

    // ---------------------------------------------------------------------
    // Hotkeys
    // ---------------------------------------------------------------------

    #[test]
    fn a_hotkeys_table_replaces_listed_keys_and_an_empty_value_unbinds() {
        let temp = TempDir::new("hotkeys");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"[hotkeys]
"<Control>t" = "tab.close"
"<Control>w" = ""
"<Control>1" = { command = "tab.focus", index = 0 }
"#,
        );
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:#?}");

        let hotkeys = &file.config().hotkeys;
        assert_eq!(hotkeys["<Control>t"].command, "tab.close");
        assert!(!hotkeys.contains_key("<Control>w"));
        assert_eq!(hotkeys["<Control>1"].command, "tab.focus");
        assert_eq!(
            hotkeys["<Control>1"].arguments,
            vec![("index".to_string(), "0".to_string())]
        );
        assert_eq!(hotkeys["<Control>n"].command, "window.new");
        assert_eq!(hotkeys["Delete"].command, "file.trash");
    }

    #[test]
    fn a_hotkey_with_an_unknown_command_or_bad_arguments_keeps_the_default() {
        let temp = TempDir::new("bad-hotkeys");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"[hotkeys]
"<Control>t" = "no.such-command"
"<Control>w" = { command = "tab.focus", index = -1 }
"<Control>n" = { command = "tab.focus" }
"#,
        );
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        assert_eq!(file.config().hotkeys["<Control>t"].command, "tab.new");
        assert_eq!(file.config().hotkeys["<Control>w"].command, "tab.close");
        assert_eq!(file.config().hotkeys["<Control>n"].command, "window.new");
        assert!(
            problems
                .iter()
                .any(|problem| problem.kind == ConfigProblemKind::UnknownCommand)
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.kind == ConfigProblemKind::InvalidHotkeyArguments)
        );
    }

    #[test]
    fn binding_a_key_back_to_its_default_deletes_the_entry_and_keeps_comments() {
        let temp = TempDir::new("hotkey-bind-default");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "# my shortcuts\n[hotkeys]\n\"<Alt>Left\" = \"nav.forward\"\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:#?}");

        file.apply(Change::BindHotkey {
            accelerator: "<Alt>Left".to_string(),
            command: "nav.back".to_string(),
        })
        .unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            !saved.contains("<Alt>Left"),
            "a key back on its default needs no entry:\n{saved}"
        );
        assert!(
            saved.contains("# my shortcuts"),
            "comments survive:\n{saved}"
        );
        assert_eq!(file.config().hotkeys["<Alt>Left"].command, "nav.back");

        let (reloaded, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:#?}");
        assert_eq!(reloaded.config().hotkeys["<Alt>Left"].command, "nav.back");
    }

    #[test]
    fn a_new_binding_is_written_and_removing_it_deletes_the_entry() {
        let temp = TempDir::new("hotkey-bind-remove");
        let home = temp.path();
        let path = temp.write("config.toml", "# shortcuts\n");
        let (mut file, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        file.apply(Change::BindHotkey {
            accelerator: "<Control>j".to_string(),
            command: "nav.back".to_string(),
        })
        .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("\"<Control>j\" = \"nav.back\""),
            "a non-default key is written:\n{saved}"
        );
        assert_eq!(file.config().hotkeys["<Control>j"].command, "nav.back");

        file.apply(Change::RemoveHotkey {
            accelerator: "<Control>j".to_string(),
        })
        .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            !saved.contains("<Control>j"),
            "removing a key that has no default deletes its entry:\n{saved}"
        );
        assert!(!file.config().hotkeys.contains_key("<Control>j"));
    }

    #[test]
    fn removing_a_default_writes_an_empty_string() {
        let temp = TempDir::new("hotkey-remove-default");
        let home = temp.path();
        let path = temp.write("config.toml", "[hotkeys]\n");
        let (mut file, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        file.apply(Change::RemoveHotkey {
            accelerator: "<Alt>Left".to_string(),
        })
        .unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("\"<Alt>Left\" = \"\""),
            "a removed default is saved as an empty string:\n{saved}"
        );
        assert!(!file.config().hotkeys.contains_key("<Alt>Left"));
    }

    #[test]
    fn resetting_a_command_gives_its_stolen_default_key_back() {
        let temp = TempDir::new("hotkey-reset");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "[hotkeys]\n\"<Alt>Left\" = \"nav.forward\"\n\"F6\" = \"nav.back\"\n",
        );
        let (mut file, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        file.apply(Change::ResetHotkey {
            command: "nav.back".to_string(),
        })
        .unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            !saved.contains("<Alt>Left") && !saved.contains("F6"),
            "reset drops the stolen and added keys:\n{saved}"
        );
        assert_eq!(file.config().hotkeys["<Alt>Left"].command, "nav.back");
        assert!(
            !file
                .config()
                .hotkeys
                .iter()
                .any(|(accelerator, hotkey)| accelerator == "F6" && hotkey.command == "nav.back")
        );
        assert_eq!(file.config().hotkeys["<Alt>Right"].command, "nav.forward");
    }

    #[test]
    fn reset_all_keeps_hand_written_entries_the_editor_does_not_list() {
        let temp = TempDir::new("hotkey-reset-all");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"# keep this comment
[hotkeys]
"<Control>1" = { command = "tab.focus", index = 0 }
"F6" = "nav.refresh"
"<Alt>Left" = ""
"<Control>t" = "tab.close"
"#,
        );
        let (mut file, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        file.apply(Change::ResetAllHotkeys).unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("tab.focus") && saved.contains("index = 0"),
            "the unlisted indexed binding stays:\n{saved}"
        );
        assert!(
            !saved.contains("F6") && !saved.contains("<Alt>Left") && !saved.contains("<Control>t"),
            "the editor's own entries are gone:\n{saved}"
        );
        assert!(saved.contains("# keep this comment"), "{saved}");

        let hotkeys = &file.config().hotkeys;
        assert_eq!(hotkeys["<Control>1"].command, "tab.focus");
        assert_eq!(
            hotkeys["<Control>1"].arguments,
            vec![("index".to_string(), "0".to_string())]
        );
        assert!(!hotkeys.contains_key("F6"));
        assert_eq!(hotkeys["<Alt>Left"].command, "nav.back");
        assert_eq!(hotkeys["<Control>t"].command, "tab.new");
    }

    #[test]
    fn a_config_that_did_not_parse_refuses_a_hotkey_change_and_writes_nothing() {
        let temp = TempDir::new("hotkey-unwritable");
        let home = temp.path();
        let original = "this is not toml [\n";
        let path = temp.write("config.toml", original);
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(!problems.is_empty());
        assert!(!file.is_writable());
        let before = file.config().clone();

        let error = file
            .apply(Change::BindHotkey {
                accelerator: "F6".to_string(),
                command: "nav.refresh".to_string(),
            })
            .expect_err("an unparsable file is never written");
        assert!(matches!(error, ApplyError::Unparsable { .. }));
        assert_eq!(file.config(), &before);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn hotkey_commands_need_a_bindable_target_and_a_non_empty_accelerator() {
        let temp = TempDir::new("hotkey-change-for");
        let home = temp.path();
        let path = temp.write("config.toml", "");
        let (file, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        let config = file.config();

        let bindable = check(
            "hotkey.set",
            &["hotkey.set", "accelerator=<Control>j", "command=nav.back"],
        );
        assert_eq!(
            change_for(&bindable, config, Path::new("/tmp")),
            Some(Change::BindHotkey {
                accelerator: "<Control>j".to_string(),
                command: "nav.back".to_string(),
            })
        );

        let unlisted = check(
            "hotkey.set",
            &["hotkey.set", "accelerator=<Control>1", "command=tab.focus"],
        );
        assert_eq!(change_for(&unlisted, config, Path::new("/tmp")), None);
        let required_argument = check(
            "hotkey.set",
            &["hotkey.set", "accelerator=F6", "command=nav.go"],
        );
        assert_eq!(
            change_for(&required_argument, config, Path::new("/tmp")),
            None
        );
        // An empty accelerator never reaches change_for: a Text argument is
        // refused by the registry's own parser.
        assert!(
            Registry::new()
                .validate(
                    Caller::Ui,
                    &Invocation::new(
                        "hotkey.set",
                        vec![
                            ("accelerator".to_string(), String::new()),
                            ("command".to_string(), "nav.back".to_string()),
                        ],
                    ),
                )
                .is_err()
        );

        assert_eq!(
            change_for(
                &check("hotkey.reset", &["hotkey.reset", "command=nav.back"]),
                config,
                Path::new("/tmp")
            ),
            Some(Change::ResetHotkey {
                command: "nav.back".to_string()
            })
        );
        assert_eq!(
            change_for(
                &check("hotkey.reset", &["hotkey.reset"]),
                config,
                Path::new("/tmp")
            ),
            Some(Change::ResetAllHotkeys)
        );
        assert_eq!(
            change_for(
                &check("hotkey.remove", &["hotkey.remove", "accelerator=<Alt>Left"]),
                config,
                Path::new("/tmp")
            ),
            Some(Change::RemoveHotkey {
                accelerator: "<Alt>Left".to_string()
            })
        );
    }

    // ---------------------------------------------------------------------
    // Saving
    // ---------------------------------------------------------------------

    #[test]
    fn a_save_rewrites_only_the_changed_key_on_a_commented_file() {
        let temp = TempDir::new("save");
        let home = temp.path();
        let original = r#"# Gimbal Files settings
[look]
scale = 1.0        # the interface scale
base = 1.0         # what 100% means
opacity = 0.65     # see-through
font = ""          # the desktop's UI font

# this table is not ours
[custom]
answer = 42
note = "keep me"
"#;
        let path = temp.write("config.toml", original);

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(
            problems.iter().all(ConfigProblem::is_warning),
            "{problems:#?}"
        );

        file.apply(Change::SetOpacity(0.75)).unwrap();
        let expected = original.replace("opacity = 0.65", "opacity = 0.75");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);

        file.apply(Change::SetFont("Inter".to_string())).unwrap();
        let expected = expected.replace("font = \"\"", "font = \"Inter\"");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }

    #[test]
    fn a_sidebar_and_section_save_keep_their_inline_formatting() {
        let temp = TempDir::new("save-inline");
        let home = temp.path();
        let original = r#"[sidebars]
left = { collapsed = false, width = 348 }    # left
right = { collapsed = false, width = 648 }   # right

[sections]
recent = "expanded"
devices = "expanded"    # devices
internal = "expanded"
remote = "expanded"
"#;
        let path = temp.write("config.toml", original);

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:#?}");

        file.apply(Change::SetSidebarWidth {
            side: Side::Left,
            width: 400,
        })
        .unwrap();
        let expected = original.replace("width = 348", "width = 400");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);

        file.apply(Change::SetSection {
            section: Section::Devices,
            state: SectionState::Collapsed,
        })
        .unwrap();
        let expected = expected.replace("devices = \"expanded\"", "devices = \"collapsed\"");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);

        file.apply(Change::SetSection {
            section: Section::Internal,
            state: SectionState::Collapsed,
        })
        .unwrap();
        let expected = expected.replace("internal = \"expanded\"", "internal = \"collapsed\"");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }

    #[test]
    fn the_internal_section_parses_writes_and_rejects_unknown_keys() {
        let temp = TempDir::new("sections-internal");
        let home = temp.path();

        // Parse: the key loads, and it is the only one of the four collapsed.
        let path = temp.write(
            "config.toml",
            "[sections]\nrecent = \"expanded\"\ninternal = \"collapsed\"\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:#?}");
        assert_eq!(file.config().sections.internal, SectionState::Collapsed);
        assert_eq!(file.config().sections.devices, SectionState::Expanded);

        // Write: toggling internal keeps the file's own keys and formatting.
        file.apply(Change::SetSection {
            section: Section::Internal,
            state: SectionState::Expanded,
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[sections]\nrecent = \"expanded\"\ninternal = \"expanded\"\n"
        );

        // A toggle when no file has a [sections] table creates it, like the
        // other sections do.
        let plain = temp.write("plain.toml", "[look]\nscale = 1.0\n");
        let (mut file, problems) = ConfigFile::load_with(&plain, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:#?}");
        file.apply(Change::SetSection {
            section: Section::Internal,
            state: SectionState::Collapsed,
        })
        .unwrap();
        let written = fs::read_to_string(&plain).unwrap();
        assert!(written.contains("[sections]"), "{written}");
        assert!(written.contains("internal = \"collapsed\""), "{written}");

        // Unknown key: reported, kept in the file, changes nothing.
        let odd = temp.write(
            "odd.toml",
            "[sections]\ninternal = \"collapsed\"\npinboard = \"expanded\"\n",
        );
        let (_file, problems) = ConfigFile::load_with(&odd, home, &SpecialFolders::default());
        assert_eq!(problems.len(), 1, "{problems:#?}");
        assert_eq!(problems[0].kind, ConfigProblemKind::UnknownKey);
        assert_eq!(problems[0].key, "sections.pinboard");
        assert_eq!(problems[0].line, 3);
    }

    #[test]
    fn an_unparsable_file_is_never_written() {
        let temp = TempDir::new("no-write");
        let home = temp.path();
        let original = "[look\nscale = 0.57\n";
        let path = temp.write("config.toml", original);

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert_eq!(problems.len(), 1);
        assert!(!file.is_writable());

        let error = file.apply(Change::SetScale(0.9)).unwrap_err();
        assert!(matches!(error, ApplyError::Unparsable { .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(file.config().look.scale, 0.9);
    }

    #[test]
    fn saving_is_atomic_and_keeps_permissions() {
        let temp = TempDir::new("atomic");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\nscale = 1.0\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        file.apply(Change::SetScale(0.9)).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[look]\nscale = 0.9\n");

        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".config.toml.tmp-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn saving_creates_the_folder_and_the_changed_key() {
        let temp = TempDir::new("create");
        let home = temp.path();
        let path = home.join("nested").join("config.toml");

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());

        file.apply(Change::SetOpacity(0.5)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[look]\nopacity = 0.5\n"
        );
    }

    #[test]
    fn pin_changes_write_the_pins_list() {
        let temp = TempDir::new("pins-save");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "[pins]\nfolders = [\"~\", \"~/Downloads\"]  # keep me\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());

        file.apply(Change::AddPin(home.join("Documents"))).unwrap();
        file.apply(Change::MovePin { from: 0, to: 2 }).unwrap();
        file.apply(Change::RemovePin(home.join("Downloads")))
            .unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("keep me"));
        assert!(saved.contains("Documents"));
        assert!(!saved.contains("Downloads"));
        assert_eq!(
            file.config().pins,
            vec![
                normalize_path(&home.join("Documents")),
                normalize_path(home),
            ]
        );
    }

    #[test]
    fn pin_changes_without_a_pin_list_keep_the_defaults() {
        // P2i found this: with no [pins] table, AddPin wrote only the new pin,
        // so the defaults were lost on the next load and a MovePin was ignored.
        let temp = TempDir::new("pins-default");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\nscale = 1.0 # keep\n");
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        let defaults = file.config().pins.clone();
        assert!(!defaults.is_empty());

        let added = PathBuf::from("/tmp/gimbal-p2c-extra-pin");
        file.apply(Change::AddPin(added.clone())).unwrap();
        let mut expected = defaults.clone();
        expected.push(added.clone());
        assert_eq!(file.config().pins, expected);
        let (reloaded, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert_eq!(reloaded.config().pins, expected);

        let last = expected.len() - 1;
        file.apply(Change::MovePin { from: last, to: 0 }).unwrap();
        let moved = expected.remove(last);
        expected.insert(0, moved);
        assert_eq!(file.config().pins, expected);
        let (reloaded, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert_eq!(reloaded.config().pins, expected);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("scale = 1.0 # keep")
        );
    }

    #[test]
    fn sort_changes_write_one_global_setting_or_one_folder_rule() {
        let temp = TempDir::new("sort-save");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"[sort]
by = "name"       # keep
order = "ascending"
folders-first = true
"#,
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());

        file.apply(Change::SetSort {
            folder: None,
            by: SortBy::Size,
            order: SortOrder::Descending,
        })
        .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("by = \"size\"       # keep"));
        assert!(saved.contains("order = \"descending\""));
        assert!(saved.contains("folders-first = true"));

        let folder = home.join("Downloads");
        file.apply(Change::SetSort {
            folder: Some(folder.clone()),
            by: SortBy::Modified,
            order: SortOrder::Descending,
        })
        .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("[[sort.folder]]"));
        assert!(saved.contains(&format!("path = \"{}\"", folder.display())));
        assert!(saved.contains("by = \"modified\""));
        // The folder rule must not touch the global sort: reload and check both.
        assert!(saved.contains("by = \"size\"       # keep"));
        let (reloaded, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        let global = reloaded.config().sort.global();
        assert_eq!(
            (global.by, global.order),
            (SortBy::Size, SortOrder::Descending)
        );
        let rule = reloaded.config().sort_for(&folder);
        assert_eq!(
            (rule.by, rule.order),
            (SortBy::Modified, SortOrder::Descending)
        );
    }

    #[test]
    fn clearing_a_folder_rule_matches_both_path_forms_and_falls_back_to_global() {
        let temp = TempDir::new("sort-clear-paths");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"[sort]
by = "size"
order = "descending"

[[sort.folder]]
path = "~/Downloads"
by = "modified"
order = "descending"
"#,
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        let downloads = home.join("Downloads");
        assert_eq!(
            file.config().sort_for(&downloads),
            SortRule {
                by: SortBy::Modified,
                order: SortOrder::Descending,
                folders_first: true,
            }
        );

        // The file wrote `~/Downloads`; clear it from the absolute path.
        file.apply(Change::ClearFolderSort {
            folder: downloads.clone(),
        })
        .expect("clears");
        assert_eq!(
            file.config().sort_for(&downloads),
            file.config().sort.global()
        );
        assert!(file.config().sort.folders.is_empty());
        assert!(
            !fs::read_to_string(&path)
                .expect("read")
                .contains("[[sort.folder]]")
        );

        // The other way round: write the absolute path, clear through `~`.
        file.apply(Change::SetSort {
            folder: Some(downloads.clone()),
            by: SortBy::Modified,
            order: SortOrder::Descending,
        })
        .expect("writes");
        let saved = fs::read_to_string(&path).expect("read");
        assert!(saved.contains(&format!("path = \"{}\"", downloads.display())));
        file.apply(Change::ClearFolderSort {
            folder: PathBuf::from("~/Downloads"),
        })
        .expect("clears through home");
        assert_eq!(
            file.config().sort_for(&downloads),
            file.config().sort.global()
        );
        assert!(file.config().sort.folders.is_empty());
    }

    #[test]
    fn clearing_a_missing_folder_rule_writes_nothing() {
        let temp = TempDir::new("sort-clear-missing");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "# untouched\n[sort]\nby = \"name\"\norder = \"ascending\"\n",
        );
        let before = fs::read_to_string(&path).expect("read");
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");

        file.apply(Change::ClearFolderSort {
            folder: home.join("Downloads"),
        })
        .expect("a no-op is not an error");

        assert_eq!(fs::read_to_string(&path).expect("read"), before);
        assert!(file.config().sort.folders.is_empty());
    }

    #[test]
    fn clearing_one_folder_rule_keeps_the_rest_of_the_file_byte_for_byte() {
        let temp = TempDir::new("sort-clear-bytes");
        let home = temp.path();
        let text = r#"# keep this comment
[look]
scale = 0.90     # keep

[sort]
by = "name"       # global
order = "ascending"
folders-first = true

[[sort.folder]]
path = "~/Downloads"
by = "modified"
order = "descending"

[[sort.folder]]
path = "/tmp/gimbal-other"   # keep this rule
by = "size"
order = "ascending"
"#;
        let path = temp.write("config.toml", text);
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");

        file.apply(Change::ClearFolderSort {
            folder: home.join("Downloads"),
        })
        .expect("clears");

        let expected = r#"# keep this comment
[look]
scale = 0.90     # keep

[sort]
by = "name"       # global
order = "ascending"
folders-first = true

[[sort.folder]]
path = "/tmp/gimbal-other"   # keep this rule
by = "size"
order = "ascending"
"#;
        assert_eq!(fs::read_to_string(&path).expect("read"), expected);
        let (reloaded, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(reloaded.config().sort.folders.len(), 1);
        assert_eq!(
            reloaded.config().sort_for(&home.join("Downloads")),
            reloaded.config().sort.global()
        );
    }

    // ---------------------------------------------------------------------
    // Commands
    // ---------------------------------------------------------------------

    #[test]
    fn every_settings_command_has_a_change_for() {
        let mut config = default_config(Path::new("/home/kyle"));
        config.look.scale = 0.9;
        let current_folder = Path::new("/home/kyle/Documents");
        config.pins = vec![PathBuf::from("/home/kyle"), PathBuf::from("/tmp")];

        let samples: &[(&str, &[&str])] = &[
            (
                "look.set-title-bar",
                &["look.set-title-bar", "title_bar=desktop"],
            ),
            ("look.reopen-windows", &["look.reopen-windows"]),
            ("view.set-scale", &["view.set-scale", "scale=0.95"]),
            ("view.zoom-in", &["view.zoom-in"]),
            ("view.zoom-out", &["view.zoom-out"]),
            ("view.split-gap-larger", &["view.split-gap-larger"]),
            ("view.split-gap-smaller", &["view.split-gap-smaller"]),
            ("view.split-gap-reset", &["view.split-gap-reset"]),
            ("view.set-opacity", &["view.set-opacity", "opacity=0.8"]),
            ("view.toggle-sidebar", &["view.toggle-sidebar", "side=left"]),
            (
                "view.toggle-section",
                &["view.toggle-section", "section=devices"],
            ),
            (
                "view.set-sort",
                &["view.set-sort", "by=name", "order=ascending"],
            ),
            ("view.clear-folder-sort", &["view.clear-folder-sort"]),
            ("view.set-hidden", &["view.set-hidden", "enabled=true"]),
            ("view.toggle-hidden", &["view.toggle-hidden"]),
            ("view.set-mode", &["view.set-mode", "mode=list"]),
            ("view.toggle-mode", &["view.toggle-mode"]),
            (
                "hotkey.set",
                &["hotkey.set", "accelerator=<Control>j", "command=nav.back"],
            ),
            ("hotkey.remove", &["hotkey.remove", "accelerator=<Alt>Left"]),
            ("hotkey.reset", &["hotkey.reset"]),
            ("pins.add", &["pins.add", "path=/tmp"]),
            ("pins.remove", &["pins.remove", "path=/tmp"]),
            ("pins.move", &["pins.move", "from=0", "to=1"]),
            ("agent.set-enabled", &["agent.set-enabled", "enabled=true"]),
            (
                "integration.set-file-chooser",
                &["integration.set-file-chooser", "enabled=true"],
            ),
        ];

        let settings: Vec<&str> = Registry::new()
            .commands()
            .iter()
            .filter(|spec| spec.effect == crate::command::Effect::Settings)
            .map(|spec| spec.name)
            .collect();
        assert_eq!(settings.len(), samples.len());

        for command_name in settings {
            // P2av: this switch writes the user's portals.conf, not
            // config.toml. P2bb's reopen action rebuilds windows instead of
            // writing anything. app.rs handles both before `change_for`, so
            // they are the Settings commands with no Change.
            if matches!(
                command_name,
                "integration.set-file-chooser" | "look.reopen-windows"
            ) {
                continue;
            }
            let Some((_, tokens)) = samples.iter().find(|(name, _)| *name == command_name) else {
                panic!("no sample invocation for Settings command `{command_name}`");
            };
            let command = check(command_name, tokens);
            assert!(
                change_for(&command, &config, current_folder).is_some(),
                "Settings command `{command_name}` has no change"
            );
        }
    }

    #[test]
    fn zoom_stops_at_the_scale_limits_and_toggles_flip() {
        let mut config = default_config(Path::new("/home/kyle"));
        let current_folder = Path::new("/home/kyle");
        // Past the old 100% top, up to 200% (Kyle, Nov 29, 2026).
        config.look.scale = 1.0;
        let zoom_in = check("view.zoom-in", &["view.zoom-in"]);
        assert_eq!(
            change_for(&zoom_in, &config, current_folder),
            Some(Change::SetScale(1.05))
        );

        config.look.scale = 1.95;
        assert_eq!(
            change_for(&zoom_in, &config, current_folder),
            Some(Change::SetScale(2.0))
        );

        config.look.scale = 2.0;
        assert_eq!(change_for(&zoom_in, &config, current_folder), None);

        config.look.scale = 0.5;
        let zoom_out = check("view.zoom-out", &["view.zoom-out"]);
        assert_eq!(change_for(&zoom_out, &config, current_folder), None);

        config.sections.devices = SectionState::Expanded;
        let toggle = check(
            "view.toggle-section",
            &["view.toggle-section", "section=devices"],
        );
        assert_eq!(
            change_for(&toggle, &config, current_folder),
            Some(Change::SetSection {
                section: Section::Devices,
                state: SectionState::Collapsed
            })
        );
        let internal_toggle = check(
            "view.toggle-section",
            &["view.toggle-section", "section=internal"],
        );
        assert_eq!(
            change_for(&internal_toggle, &config, current_folder),
            Some(Change::SetSection {
                section: Section::Internal,
                state: SectionState::Collapsed
            }),
            "the Internal Drives choice toggles from its default like the others"
        );
    }

    #[test]
    fn set_scale_and_sort_map_to_the_expected_changes() {
        let config = default_config(Path::new("/home/kyle"));
        let current_folder = Path::new("/home/kyle/Documents");

        let scale = check("view.set-scale", &["view.set-scale", "scale=0.85"]);
        assert_eq!(
            change_for(&scale, &config, current_folder),
            Some(Change::SetScale(0.85))
        );

        let sort = check(
            "view.set-sort",
            &[
                "view.set-sort",
                "by=size",
                "order=descending",
                "scope=global",
            ],
        );
        assert_eq!(
            change_for(&sort, &config, current_folder),
            Some(Change::SetSort {
                folder: None,
                by: SortBy::Size,
                order: SortOrder::Descending
            })
        );
    }

    #[test]
    fn commands_that_need_the_current_folder_use_the_argument() {
        let config = default_config(Path::new("/home/kyle"));
        let current_folder = Path::new("/tmp/gimbal-p2e-current");

        let sort = check(
            "view.set-sort",
            &["view.set-sort", "by=modified", "order=descending"],
        );
        assert_eq!(
            change_for(&sort, &config, current_folder),
            Some(Change::SetSort {
                folder: Some(current_folder.to_path_buf()),
                by: SortBy::Modified,
                order: SortOrder::Descending
            })
        );

        let add = check("pins.add", &["pins.add"]);
        assert_eq!(
            change_for(&add, &config, current_folder),
            Some(Change::AddPin(current_folder.to_path_buf()))
        );

        let explicit = check("pins.add", &["pins.add", "path=/tmp/explicit"]);
        assert_eq!(
            change_for(&explicit, &config, current_folder),
            Some(Change::AddPin(PathBuf::from("/tmp/explicit")))
        );
    }

    #[test]
    fn prints_a_sample_problem_list() {
        let temp = TempDir::new("sample-problems");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            r#"[look]
scale = 0.57       # off the step
base = 3.0         # too large
font = "Inter"     # good

[sidebars]
left = { collapsed = false, width = 250 }

[hotkeys]
"<Control>t" = "no.such-command"

[surprise]
answer = 42
"#,
        );
        let (_file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());

        println!("sample problems:");
        for problem in &problems {
            println!("{problem}");
        }

        assert_eq!(problems.len(), 5);
    }

    // ---------------------------------------------------------------------
    // P2n: the local automation switch
    // ---------------------------------------------------------------------

    #[test]
    fn automation_defaults_off_for_missing_and_old_configs() {
        let temp = TempDir::new("agent-default");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\nscale = 1.0\n");
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!file.config().agent.enabled);

        let missing = temp.path().join("absent.toml");
        let (file, problems) = ConfigFile::load_with(&missing, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(!file.config().agent.enabled);
    }

    #[test]
    fn automation_reads_true_and_wrong_types_leave_it_off_with_a_problem() {
        let temp = TempDir::new("agent-load");
        let home = temp.path();
        let path = temp.write("config.toml", "[agent]\nenabled = true\n");
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(file.config().agent.enabled);

        let bad = temp.write("bad.toml", "[agent]\nenabled = \"yes\"\n");
        let (file, problems) = ConfigFile::load_with(&bad, home, &SpecialFolders::default());
        assert!(!file.config().agent.enabled);
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].kind, ConfigProblemKind::WrongType);

        let unknown = temp.write("unknown.toml", "[agent]\nenabled = true\nextra = 1\n");
        let (file, problems) = ConfigFile::load_with(&unknown, home, &SpecialFolders::default());
        assert!(!file.config().agent.enabled);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].is_warning());

        let parse = temp.write("parse.toml", "[agent\nenabled = true\n");
        let (file, problems) = ConfigFile::load_with(&parse, home, &SpecialFolders::default());
        assert!(!file.config().agent.enabled);
        assert_eq!(problems[0].kind, ConfigProblemKind::Parse);
    }

    #[test]
    fn an_invalid_agent_section_is_off_in_every_key_order() {
        let temp = TempDir::new("agent-invalid-order");
        let home = temp.path();
        let cases = [
            (
                "key-first",
                "[agent]\nunrecognized = true\nenabled = true\n",
            ),
            (
                "enabled-first",
                "[agent]\nenabled = true\nunrecognized = true\n",
            ),
            ("wrong-shape", "agent = true\n"),
            ("array-shape", "agent = [true]\n"),
            (
                "mixed-type",
                "[agent]\nenabled = true\nnested = { value = 1 }\n",
            ),
            ("enabled-string", "[agent]\nenabled = \"true\"\nextra = 1\n"),
        ];
        for (name, text) in cases {
            let path = temp.write(&format!("{name}.toml"), text);
            let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
            assert!(
                !file.config().agent.enabled,
                "{name} enabled automation despite a problem: {problems:?}"
            );
            assert!(!problems.is_empty(), "{name} was not diagnosed");
        }
    }

    #[test]
    fn automation_saves_one_key_and_preserves_comments_and_other_settings() {
        let temp = TempDir::new("agent-save");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "# keep this comment\n[look]\nscale = 0.9\n\n[pins]\nfolders = []\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        file.apply(Change::SetAgentEnabled(true)).expect("saves");

        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# keep this comment"), "{text}");
        assert!(text.contains("scale = 0.9"), "{text}");
        assert!(text.contains("[agent]"), "{text}");
        assert!(text.contains("enabled = true"), "{text}");

        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(file.config().agent.enabled);
    }

    #[test]
    fn automation_save_on_an_unparsable_file_reports_and_does_not_overwrite() {
        let temp = TempDir::new("agent-unparsable");
        let home = temp.path();
        let path = temp.write("config.toml", "[agent\nenabled = true\n");
        let original = fs::read_to_string(&path).expect("read");
        let (mut file, _problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(!file.is_writable());
        let error = file.apply(Change::SetAgentEnabled(true)).unwrap_err();
        assert!(matches!(error, ApplyError::Unparsable { .. }));
        assert_eq!(fs::read_to_string(&path).expect("read"), original);
    }

    #[test]
    fn a_failed_automation_save_leaves_memory_and_the_document_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new("agent-write-fail");
        let home = temp.path();
        let folder = home.join("locked");
        fs::create_dir_all(&folder).expect("folder");
        let path = folder.join("config.toml");
        fs::write(&path, "[agent]\nenabled = false\n").expect("file");
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(!file.config().agent.enabled);

        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).expect("read-only");
        let error = file.apply_agent_enabled(true).unwrap_err();
        assert!(matches!(error, ApplyError::Io(_)));
        assert!(!file.config().agent.enabled);
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "[agent]\nenabled = false\n"
        );

        // Once writable, the ordinary save still writes only false.
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).expect("writable");
        file.apply_agent_enabled(false).expect("saves false");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "[agent]\nenabled = false\n"
        );
    }

    #[test]
    fn automation_cannot_be_bound_to_a_hotkey() {
        let temp = TempDir::new("agent-hotkey");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "[hotkeys]\n\"<Control>j\" = \"agent.set-enabled\"\n",
        );
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(!file.config().agent.enabled);
        assert!(!file.config().hotkeys.contains_key("<Control>j"));
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].kind, ConfigProblemKind::InvalidHotkeyArguments);
        assert!(problems[0].message.contains("may not run"));
    }

    #[test]
    fn automation_change_comes_from_the_typed_bool_argument() {
        let home = Path::new("/tmp/home");
        let config = default_config(home);
        let enabled = check("agent.set-enabled", &["agent.set-enabled", "enabled=true"]);
        assert_eq!(
            change_for(&enabled, &config, home),
            Some(Change::SetAgentEnabled(true))
        );
        let disabled = check("agent.set-enabled", &["agent.set-enabled", "enabled=false"]);
        assert_eq!(
            change_for(&disabled, &config, home),
            Some(Change::SetAgentEnabled(false))
        );
    }

    // ---------------------------------------------------------------------
    // P2v: the notice-only update check
    // ---------------------------------------------------------------------

    #[test]
    fn update_checks_default_on_and_read_false() {
        let temp = TempDir::new("updates-default");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\nscale = 1.0\n");
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(file.config().updates.check);

        let missing = temp.path().join("absent.toml");
        let (file, problems) = ConfigFile::load_with(&missing, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(file.config().updates.check);

        let off = temp.write("off.toml", "[updates]\ncheck = false\n");
        let (file, problems) = ConfigFile::load_with(&off, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!file.config().updates.check);

        let on = temp.write("on.toml", "[updates]\ncheck = true\n");
        let (file, problems) = ConfigFile::load_with(&on, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(file.config().updates.check);
    }

    #[test]
    fn an_invalid_updates_section_leaves_the_default_on_in_every_key_order() {
        let temp = TempDir::new("updates-invalid");
        let home = temp.path();
        let cases = [
            ("unknown-first", "[updates]\nextra = 1\ncheck = false\n"),
            ("unknown-last", "[updates]\ncheck = false\nextra = 1\n"),
            ("wrong-shape", "updates = false\n"),
            ("array-shape", "updates = [false]\n"),
            ("wrong-type", "[updates]\ncheck = \"no\"\n"),
            (
                "nested",
                "[updates]\ncheck = false\nnested = { value = 1 }\n",
            ),
        ];
        for (name, text) in cases {
            let path = temp.write(&format!("{name}.toml"), text);
            let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
            assert!(
                file.config().updates.check,
                "{name} changed the default despite a problem: {problems:?}"
            );
            assert!(!problems.is_empty(), "{name} was not diagnosed");
        }

        let parse = temp.write("parse.toml", "[updates\ncheck = false\n");
        let (file, problems) = ConfigFile::load_with(&parse, home, &SpecialFolders::default());
        assert!(file.config().updates.check);
        assert_eq!(problems[0].kind, ConfigProblemKind::Parse);
    }

    #[test]
    fn updates_save_one_key_and_preserve_comments_and_other_settings() {
        let temp = TempDir::new("updates-save");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "# keep this comment\n[look]\nscale = 0.9\n\n[agent]\nenabled = true\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        file.apply(Change::SetUpdatesEnabled(false)).expect("saves");

        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# keep this comment"), "{text}");
        assert!(text.contains("scale = 0.9"), "{text}");
        assert!(text.contains("[agent]\nenabled = true"), "{text}");
        assert!(text.contains("[updates]"), "{text}");
        assert!(text.contains("check = false"), "{text}");

        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(!file.config().updates.check);
    }

    #[test]
    fn updates_change_comes_from_the_typed_bool_argument() {
        let home = Path::new("/tmp/home");
        let config = default_config(home);
        let disabled = check(
            "updates.set-enabled",
            &["updates.set-enabled", "enabled=false"],
        );
        assert_eq!(
            change_for(&disabled, &config, home),
            Some(Change::SetUpdatesEnabled(false))
        );
        let enabled = check(
            "updates.set-enabled",
            &["updates.set-enabled", "enabled=true"],
        );
        assert_eq!(
            change_for(&enabled, &config, home),
            Some(Change::SetUpdatesEnabled(true))
        );
    }

    // ---------------------------------------------------------------------
    // P2x: the FileManager1 integration switch
    // ---------------------------------------------------------------------

    #[test]
    fn show_in_folder_defaults_off_and_reads_true_and_false() {
        let temp = TempDir::new("integration-default");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\nscale = 1.0\n");
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!file.config().integration.show_in_folder);

        let missing = temp.path().join("absent.toml");
        let (file, problems) = ConfigFile::load_with(&missing, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(!file.config().integration.show_in_folder);

        let on = temp.write("on.toml", "[integration]\nshow_in_folder = true\n");
        let (file, problems) = ConfigFile::load_with(&on, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(file.config().integration.show_in_folder);

        let off = temp.write("off.toml", "[integration]\nshow_in_folder = false\n");
        let (file, problems) = ConfigFile::load_with(&off, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(!file.config().integration.show_in_folder);
    }

    #[test]
    fn an_invalid_integration_section_leaves_the_default_off() {
        let temp = TempDir::new("integration-invalid");
        let home = temp.path();
        let cases = [
            (
                "unknown-first",
                "[integration]\nextra = 1\nshow_in_folder = true\n",
            ),
            (
                "unknown-last",
                "[integration]\nshow_in_folder = true\nextra = 1\n",
            ),
            ("wrong-shape", "integration = false\n"),
            ("array-shape", "integration = [true]\n"),
            ("wrong-type", "[integration]\nshow_in_folder = \"yes\"\n"),
            (
                "nested",
                "[integration]\nshow_in_folder = true\nnested = { value = 1 }\n",
            ),
        ];
        for (name, text) in cases {
            let path = temp.write(&format!("{name}.toml"), text);
            let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
            assert!(
                !file.config().integration.show_in_folder,
                "{name} changed the default despite a problem: {problems:?}"
            );
            assert!(!problems.is_empty(), "{name} was not diagnosed");
        }

        let parse = temp.write("parse.toml", "[integration\nshow_in_folder = true\n");
        let (file, problems) = ConfigFile::load_with(&parse, home, &SpecialFolders::default());
        assert!(!file.config().integration.show_in_folder);
        assert_eq!(problems[0].kind, ConfigProblemKind::Parse);
    }

    #[test]
    fn integration_save_one_key_and_preserve_comments_and_other_settings() {
        let temp = TempDir::new("integration-save");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "# keep this comment\n[look]\nscale = 0.9\n\n[updates]\ncheck = false\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        file.apply(Change::SetShowInFolder(true)).expect("saves");

        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# keep this comment"), "{text}");
        assert!(text.contains("scale = 0.9"), "{text}");
        assert!(text.contains("[updates]\ncheck = false"), "{text}");
        assert!(text.contains("[integration]"), "{text}");
        assert!(text.contains("show_in_folder = true"), "{text}");

        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(file.config().integration.show_in_folder);
    }

    #[test]
    fn show_in_folder_change_comes_from_the_typed_bool_argument() {
        let home = Path::new("/tmp/home");
        let config = default_config(home);
        let enabled = check(
            "integration.set-show-in-folder",
            &["integration.set-show-in-folder", "enabled=true"],
        );
        assert_eq!(
            change_for(&enabled, &config, home),
            Some(Change::SetShowInFolder(true))
        );
        let disabled = check(
            "integration.set-show-in-folder",
            &["integration.set-show-in-folder", "enabled=false"],
        );
        assert_eq!(
            change_for(&disabled, &config, home),
            Some(Change::SetShowInFolder(false))
        );
    }

    // ---------------------------------------------------------------------
    // P2aj: the hidden-files switch
    // ---------------------------------------------------------------------

    #[test]
    fn hidden_files_default_off_and_read_both_ways() {
        let temp = TempDir::new("view-default");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\nscale = 1.0\n");
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!file.config().view.show_hidden);

        let missing = temp.path().join("absent.toml");
        let (file, problems) = ConfigFile::load_with(&missing, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(!file.config().view.show_hidden);

        let on = temp.write("on.toml", "[view]\nshow_hidden = true\n");
        let (file, problems) = ConfigFile::load_with(&on, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(file.config().view.show_hidden);

        let off = temp.write("off.toml", "[view]\nshow_hidden = false\n");
        let (file, problems) = ConfigFile::load_with(&off, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(!file.config().view.show_hidden);
    }

    #[test]
    fn an_invalid_view_section_leaves_the_default_off_in_every_key_order() {
        let temp = TempDir::new("view-invalid");
        let home = temp.path();
        let cases = [
            ("unknown-first", "[view]\nextra = 1\nshow_hidden = true\n"),
            ("unknown-last", "[view]\nshow_hidden = true\nextra = 1\n"),
            ("wrong-shape", "view = true\n"),
            ("array-shape", "view = [true]\n"),
            ("wrong-type", "[view]\nshow_hidden = \"yes\"\n"),
            (
                "nested",
                "[view]\nshow_hidden = true\nnested = { value = 1 }\n",
            ),
        ];
        for (name, text) in cases {
            let path = temp.write(&format!("{name}.toml"), text);
            let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
            assert!(
                !file.config().view.show_hidden,
                "{name} changed the default despite a problem: {problems:?}"
            );
            assert!(!problems.is_empty(), "{name} was not diagnosed");
        }

        let parse = temp.write("parse.toml", "[view\nshow_hidden = true\n");
        let (file, problems) = ConfigFile::load_with(&parse, home, &SpecialFolders::default());
        assert!(!file.config().view.show_hidden);
        assert_eq!(problems[0].kind, ConfigProblemKind::Parse);
    }

    #[test]
    fn split_gap_reads_0_16_and_48_and_rejects_the_rest() {
        let temp = TempDir::new("split-gap");
        let home = temp.path();
        for gap in [0, 16, 48] {
            let path = temp.write(
                &format!("gap-{gap}.toml"),
                &format!("[view]\nsplit_gap = {gap}\n"),
            );
            let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(file.config().view.split_gap, gap);
        }
        for (name, text) in [
            ("negative", "[view]\nsplit_gap = -4\n"),
            ("too-wide", "[view]\nsplit_gap = 52\n"),
            ("fraction", "[view]\nsplit_gap = 7.5\n"),
            ("text", "[view]\nsplit_gap = \"wide\"\n"),
        ] {
            let path = temp.write(&format!("{name}.toml"), text);
            let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
            assert!(!problems.is_empty(), "{name}");
            assert_eq!(file.config().view.split_gap, DEFAULT_SPLIT_GAP, "{name}");
        }
    }

    #[test]
    fn split_gap_steps_by_four_stops_at_the_ends_and_saves_one_key() {
        let temp = TempDir::new("split-gap-steps");
        let home = temp.path();
        let path = temp.write("config.toml", "# mine\n[view]\nmode = \"list\"\n");
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        let folder = Path::new("/tmp");
        let larger = check("view.split-gap-larger", &["view.split-gap-larger"]);
        let smaller = check("view.split-gap-smaller", &["view.split-gap-smaller"]);
        let reset = check("view.split-gap-reset", &["view.split-gap-reset"]);
        assert_eq!(
            change_for(&larger, file.config(), folder),
            Some(Change::SetSplitGap(20))
        );
        assert_eq!(
            change_for(&smaller, file.config(), folder),
            Some(Change::SetSplitGap(12))
        );
        file.apply(Change::SetSplitGap(48)).expect("saves");
        assert_eq!(change_for(&larger, file.config(), folder), None);
        file.apply(Change::SetSplitGap(0)).expect("saves");
        assert_eq!(change_for(&smaller, file.config(), folder), None);
        assert_eq!(
            change_for(&reset, file.config(), folder),
            Some(Change::SetSplitGap(16))
        );
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# mine"), "{text}");
        assert!(text.contains("mode = \"list\""), "{text}");
        assert!(text.contains("split_gap = 0"), "{text}");
        let (file, _) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert_eq!(file.config().view.split_gap, 0);
    }

    #[test]
    fn show_hidden_saves_one_key_and_preserves_comments_and_other_settings() {
        let temp = TempDir::new("view-save");
        let home = temp.path();
        let path = temp.write(
            "config.toml",
            "# keep this comment\n[look]\nscale = 0.9\n\n[updates]\ncheck = false\n",
        );
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        file.apply(Change::SetShowHidden(true)).expect("saves");

        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# keep this comment"), "{text}");
        assert!(text.contains("scale = 0.9"), "{text}");
        assert!(text.contains("[updates]\ncheck = false"), "{text}");
        assert!(text.contains("[view]"), "{text}");
        assert!(text.contains("show_hidden = true"), "{text}");

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty());
        assert!(file.config().view.show_hidden);

        file.apply(Change::SetShowHidden(false)).expect("saves");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("show_hidden = false"), "{text}");
    }

    #[test]
    fn show_hidden_change_comes_from_the_bool_and_toggle_flips_the_saved_value() {
        let home = Path::new("/tmp/home");
        let config = default_config(home);
        let on = check("view.set-hidden", &["view.set-hidden", "enabled=true"]);
        assert_eq!(
            change_for(&on, &config, home),
            Some(Change::SetShowHidden(true))
        );
        let off = check("view.set-hidden", &["view.set-hidden", "enabled=false"]);
        assert_eq!(
            change_for(&off, &config, home),
            Some(Change::SetShowHidden(false))
        );

        let toggle = check("view.toggle-hidden", &["view.toggle-hidden"]);
        assert_eq!(
            change_for(&toggle, &config, home),
            Some(Change::SetShowHidden(true)),
            "hidden files are off, so the toggle turns them on"
        );
        let mut shown = config.clone();
        shown.view.show_hidden = true;
        assert_eq!(
            change_for(&toggle, &shown, home),
            Some(Change::SetShowHidden(false)),
            "hidden files are on, so the toggle turns them off"
        );
    }

    #[test]
    fn view_mode_round_trips_and_an_unknown_value_falls_back_to_grid() {
        let temp = TempDir::new("view-mode");
        let home = temp.path();
        let path = temp.write("config.toml", "[view]\nmode = \"list\"\n");
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(file.config().view.mode, ViewMode::List);

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        file.apply(Change::SetViewMode(ViewMode::Grid))
            .expect("saves");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("mode = \"grid\""), "{text}");

        let bad = temp.write("bad.toml", "[view]\nmode = \"table\"\n");
        let (file, problems) = ConfigFile::load_with(&bad, home, &SpecialFolders::default());
        assert_eq!(file.config().view.mode, ViewMode::Grid);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].kind, ConfigProblemKind::BadChoice);
        assert_eq!(problems[0].key, "view.mode");

        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            file.config().view.mode,
            ViewMode::Grid,
            "the last save kept the grid"
        );
    }

    #[test]
    fn view_mode_changes_parse_the_choice_and_the_flip_comes_from_the_saved_mode() {
        let home = Path::new("/tmp/home");
        let config = default_config(home);
        let list = check("view.set-mode", &["view.set-mode", "mode=list"]);
        assert_eq!(
            change_for(&list, &config, home),
            Some(Change::SetViewMode(ViewMode::List))
        );
        let grid = check("view.set-mode", &["view.set-mode", "mode=grid"]);
        assert_eq!(
            change_for(&grid, &config, home),
            Some(Change::SetViewMode(ViewMode::Grid))
        );
        let toggle = check("view.toggle-mode", &["view.toggle-mode"]);
        assert_eq!(
            change_for(&toggle, &config, home),
            Some(Change::SetViewMode(ViewMode::List)),
            "the grid is showing, so the flip asks for the list"
        );
        let mut listed = config.clone();
        listed.view.mode = ViewMode::List;
        assert_eq!(
            change_for(&toggle, &listed, home),
            Some(Change::SetViewMode(ViewMode::Grid)),
            "the list is showing, so the flip asks for the grid"
        );
    }

    #[test]
    fn title_bar_round_trips_and_an_unknown_value_falls_back_to_gimbal() {
        let temp = TempDir::new("title-bar");
        let home = temp.path();
        let path = temp.write("config.toml", "[look]\ntitle_bar = \"desktop\"\n");
        let (file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(file.config().look.title_bar, TitleBarMode::Desktop);

        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        file.apply(Change::SetTitleBar(TitleBarMode::Gimbal))
            .expect("saves");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("title_bar = \"gimbal\""), "{text}");

        let bad = temp.write("bad.toml", "[look]\ntitle_bar = \"mango\"\n");
        let (file, problems) = ConfigFile::load_with(&bad, home, &SpecialFolders::default());
        assert_eq!(file.config().look.title_bar, TitleBarMode::Gimbal);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].kind, ConfigProblemKind::BadChoice);
        assert_eq!(problems[0].key, "look.title_bar");

        let home = Path::new("/tmp/home");
        let config = default_config(home);
        let desktop = check(
            "look.set-title-bar",
            &["look.set-title-bar", "title_bar=desktop"],
        );
        assert_eq!(
            change_for(&desktop, &config, home),
            Some(Change::SetTitleBar(TitleBarMode::Desktop))
        );
        let gimbal = check(
            "look.set-title-bar",
            &["look.set-title-bar", "title_bar=gimbal"],
        );
        assert_eq!(
            change_for(&gimbal, &config, home),
            Some(Change::SetTitleBar(TitleBarMode::Gimbal))
        );
        assert_eq!(TitleBarMode::parse("desktop"), Some(TitleBarMode::Desktop));
        assert_eq!(TitleBarMode::Desktop.as_str(), "desktop");
        assert_eq!(TitleBarMode::parse("Mango"), None);
    }

    #[test]
    fn created_sorts_parse_and_round_trip_through_a_folder_rule() {
        assert_eq!(SortBy::parse("created"), Some(SortBy::Created));
        assert_eq!(SortBy::Created.as_str(), "created");

        let temp = TempDir::new("created-sort");
        let home = temp.path();
        let folder = home.join("folder");
        let text = format!(
            "[sort]\nby = \"created\"\norder = \"descending\"\n\n[[sort.folder]]\npath = \"{}\"\nby = \"created\"\norder = \"ascending\"\n",
            folder.display()
        );
        let path = temp.write("config.toml", &text);
        let (mut file, problems) = ConfigFile::load_with(&path, home, &SpecialFolders::default());
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(file.config().sort.by, SortBy::Created);
        assert_eq!(file.config().sort_for(&folder).by, SortBy::Created);
        assert_eq!(file.config().sort_for(&folder).order, SortOrder::Ascending);

        file.apply(Change::ClearFolderSort {
            folder: folder.clone(),
        })
        .expect("saves");
        assert_eq!(file.config().sort_for(&folder).by, SortBy::Created);
        assert_eq!(file.config().sort_for(&folder).order, SortOrder::Descending);
    }

    #[test]
    fn view_layers_under_the_defaults_file() {
        let temp = TempDir::new("defaults-view");
        let home = temp.path();
        let user_missing = temp.path().join("absent-user.toml");
        let defaults = temp.write("defaults.toml", "[view]\nshow_hidden = true\n");

        let (file, problems) = load_layered(&user_missing, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(
            file.config().view.show_hidden,
            "a GimbalOS default applies where the user set nothing"
        );

        let user_off = temp.write("off.toml", "[view]\nshow_hidden = false\n");
        let (file, problems) = load_layered(&user_off, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(
            !file.config().view.show_hidden,
            "the user's false must win over the defaults file"
        );

        let wrong = temp.write("wrong-defaults.toml", "[view]\nshow_hidden = \"yes\"\n");
        let (file, problems) = load_layered(&user_missing, Some(&wrong), home);
        assert!(!file.config().view.show_hidden);
        assert!(
            problems
                .iter()
                .any(|problem| problem.file == wrong && !problem.is_warning()),
            "{problems:?}"
        );

        // The save still writes only the user's file, as with the other
        // layered sections.
        let user = temp.path().join("user.toml");
        let (mut file, problems) = load_layered(&user, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        file.apply(Change::SetShowHidden(false)).expect("saves");
        let defaults_text = fs::read_to_string(&defaults).expect("defaults");
        assert!(
            defaults_text.contains("show_hidden = true"),
            "the defaults file changed: {defaults_text}"
        );
        let text = fs::read_to_string(&user).expect("user file");
        assert!(text.contains("show_hidden = false"), "{text}");
    }

    // ---------------------------------------------------------------------
    // P2ac: system-wide defaults
    // ---------------------------------------------------------------------

    fn load_layered(
        user: &Path,
        defaults: Option<&Path>,
        home: &Path,
    ) -> (ConfigFile, Vec<ConfigProblem>) {
        ConfigFile::load_with_defaults(user, defaults, home, &SpecialFolders::default())
    }

    #[test]
    fn the_defaults_file_layers_under_the_user_file() {
        let temp = TempDir::new("defaults-layer");
        let home = temp.path();
        let user_missing = temp.path().join("absent-user.toml");
        let defaults = temp.write("defaults.toml", "[integration]\nshow_in_folder = true\n");

        let (file, problems) = load_layered(&user_missing, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(file.config().integration.show_in_folder);

        let user_only = temp.write("on.toml", "[integration]\nshow_in_folder = true\n");
        let (file, problems) = load_layered(&user_only, None, home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(file.config().integration.show_in_folder);

        let user_off = temp.write("off.toml", "[integration]\nshow_in_folder = false\n");
        let (file, problems) = load_layered(&user_off, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(
            !file.config().integration.show_in_folder,
            "the user's false must win over the defaults file"
        );
    }

    #[test]
    fn the_defaults_file_is_taken_from_the_first_xdg_entry_that_has_one() {
        let temp = TempDir::new("defaults-xdg");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir_all(second.join(CONFIG_DIR)).expect("second config dir");
        let defaults = second.join(CONFIG_DIR).join(CONFIG_FILE);
        fs::write(&defaults, "[integration]\nshow_in_folder = true\n").expect("defaults");

        let dirs = format!("{}:{}", first.display(), second.display());
        assert_eq!(defaults_config_path(Some(&dirs)), Some(defaults.clone()));

        let home = temp.path();
        let user = temp.path().join("absent-user.toml");
        let (file, problems) = load_layered(&user, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(file.config().integration.show_in_folder);
    }

    #[test]
    fn a_bad_defaults_file_is_reported_and_gimbal_still_loads() {
        let temp = TempDir::new("defaults-bad");
        let home = temp.path();
        let user = temp.write("user.toml", "[integration]\nshow_in_folder = true\n");
        let parse = temp.write("parse-defaults.toml", "[integration\n");
        let (file, problems) = load_layered(&user, Some(&parse), home);
        assert!(file.config().integration.show_in_folder);
        assert!(
            problems
                .iter()
                .any(|problem| problem.file == parse && problem.kind == ConfigProblemKind::Parse),
            "{problems:?}"
        );

        let wrong = temp.write(
            "wrong-defaults.toml",
            "[integration]\nshow_in_folder = \"yes\"\n",
        );
        let missing_user = temp.path().join("absent-user.toml");
        let (file, problems) = load_layered(&missing_user, Some(&wrong), home);
        assert!(!file.config().integration.show_in_folder);
        assert!(
            problems
                .iter()
                .any(|problem| problem.file == wrong && !problem.is_warning()),
            "{problems:?}"
        );
    }

    #[test]
    fn the_agent_switch_is_never_taken_from_the_defaults_file() {
        let temp = TempDir::new("defaults-agent");
        let home = temp.path();
        let user = temp.path().join("absent-user.toml");
        let defaults = temp.write(
            "defaults.toml",
            "[agent]\nenabled = true\n\n[integration]\nshow_in_folder = true\n",
        );

        let (file, problems) = load_layered(&user, Some(&defaults), home);
        assert!(!file.config().agent.enabled, "automation stayed on");
        assert!(file.config().integration.show_in_folder);
        assert!(
            problems.iter().any(|problem| {
                problem.file == defaults
                    && problem.kind == ConfigProblemKind::IgnoredInDefaults
                    && problem.key == "agent.enabled"
            }),
            "{problems:?}"
        );
    }

    #[test]
    fn the_user_can_still_turn_the_agent_on_over_the_defaults_file() {
        let temp = TempDir::new("defaults-agent-user");
        let home = temp.path();
        let defaults = temp.write("defaults.toml", "[agent]\nenabled = true\n");
        let user = temp.write("user.toml", "[agent]\nenabled = true\n");

        let (file, problems) = load_layered(&user, Some(&defaults), home);
        assert!(file.config().agent.enabled);
        assert!(
            problems.iter().any(|problem| {
                problem.file == defaults && problem.kind == ConfigProblemKind::IgnoredInDefaults
            }),
            "{problems:?}"
        );
    }

    #[test]
    fn updates_layer_and_non_simple_sections_are_reported_and_ignored() {
        let temp = TempDir::new("defaults-updates");
        let home = temp.path();
        let user = temp.path().join("absent-user.toml");
        let defaults = temp.write(
            "defaults.toml",
            "[updates]\ncheck = false\n\n[look]\nscale = 0.5\n",
        );

        let (file, problems) = load_layered(&user, Some(&defaults), home);
        assert!(!file.config().updates.check);
        assert_eq!(file.config().look.scale, DEFAULT_SCALE);
        assert!(
            problems.iter().any(|problem| {
                problem.file == defaults
                    && problem.kind == ConfigProblemKind::NotLayered
                    && problem.key == "look"
            }),
            "{problems:?}"
        );

        let user_on = temp.write("user-on.toml", "[updates]\ncheck = true\n");
        let (file, problems) = load_layered(&user_on, Some(&defaults), home);
        assert!(file.config().updates.check);
        assert!(
            problems.iter().all(|problem| problem.file != user_on),
            "the user file has no problems: {problems:?}"
        );
    }

    #[test]
    fn a_settings_write_after_a_default_only_touches_the_user_file() {
        let temp = TempDir::new("defaults-save");
        let home = temp.path();
        let defaults = temp.write("defaults.toml", "[integration]\nshow_in_folder = true\n");
        let user = temp.path().join("user.toml");

        let (mut file, problems) = load_layered(&user, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(file.config().integration.show_in_folder);
        file.apply(Change::SetShowInFolder(false))
            .expect("the user file is created and written");

        let defaults_text = fs::read_to_string(&defaults).expect("defaults");
        assert!(
            defaults_text.contains("show_in_folder = true"),
            "the defaults file changed: {defaults_text}"
        );
        let user_text = fs::read_to_string(&user).expect("user file");
        assert!(user_text.contains("show_in_folder = false"), "{user_text}");

        let (file, problems) = load_layered(&user, Some(&defaults), home);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(
            !file.config().integration.show_in_folder,
            "the user's off must survive a restart"
        );
    }
}
