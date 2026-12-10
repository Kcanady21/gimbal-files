// SPDX-License-Identifier: GPL-3.0-or-later
//! The session file: the workspace's windows, groups and tabs as TOML.
//!
//! The app owns this file. It lives at
//! `$XDG_STATE_HOME/gimbal-files/session.toml`, or under
//! `~/.local/state` when `XDG_STATE_HOME` is unset or relative. Every save
//! writes the whole document through [`crate::fsutil::save_atomic`].
//!
//! Ids are never written. Groups refer to their tabs by position, windows
//! refer to their groups by position, and a restore gives every window, group
//! and tab a fresh id. A path or name that is not UTF-8 is written as an inline
//! table `{ bytes = [ … ] }`; both forms are read.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use toml_edit::{Array, ArrayOfTables, Document, DocumentMut, InlineTable, Item, Table, Value};

use crate::fsutil;
use crate::workspace::{
    FileSelection, Group, GroupId, Heights, RestoreData, RestoreGroup, RestoreProblem, RestoreTab,
    RestoreWindow, SplitLayout, Tab, TabId, Width, Window, Workspace,
};

pub const SESSION_DIR: &str = "gimbal-files";
pub const SESSION_FILE: &str = "session.toml";
pub const SESSION_VERSION: i64 = 1;

/// The session path as a pure function of `XDG_STATE_HOME` and the home
/// folder. A relative or missing XDG directory falls back to
/// `~/.local/state`.
pub fn session_path(xdg_state_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    match xdg_state_home {
        Some(directory) if directory.is_absolute() => {
            Some(directory.join(SESSION_DIR).join(SESSION_FILE))
        }
        _ => home.map(|home| {
            home.join(".local")
                .join("state")
                .join(SESSION_DIR)
                .join(SESSION_FILE)
        }),
    }
}

/// The session path from the process environment and `HOME`.
pub fn default_session_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    session_path(xdg.as_deref(), home.as_deref())
}

/// What was wrong with a session file, or what `load` had to move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionProblem {
    /// The file could not be read.
    Read { path: PathBuf, message: String },
    /// The file was not valid TOML.
    Parse { path: PathBuf, message: String },
    /// The file's `version` was missing or not 1.
    UnsupportedVersion { path: PathBuf, version: Option<i64> },
    /// A tab's folder no longer exists; it opened its nearest existing parent,
    /// or home.
    MissingFolder { path: PathBuf, fallback: PathBuf },
    /// A repair [`Workspace::restore`] made.
    Restore(RestoreProblem),
}

impl fmt::Display for SessionProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, message } => {
                write!(
                    f,
                    "{}: could not read the session: {message}",
                    path.display()
                )
            }
            Self::Parse { path, message } => {
                write!(
                    f,
                    "{}: could not parse the session: {message}",
                    path.display()
                )
            }
            Self::UnsupportedVersion { path, version } => match version {
                Some(version) => write!(
                    f,
                    "{}: session version {version} is not supported; expected {SESSION_VERSION}",
                    path.display()
                ),
                None => write!(
                    f,
                    "{}: the session has no version; expected {SESSION_VERSION}",
                    path.display()
                ),
            },
            Self::MissingFolder { path, fallback } => write!(
                f,
                "{}: folder no longer exists; opened {}",
                path.display(),
                fallback.display()
            ),
            Self::Restore(problem) => problem.fmt(f),
        }
    }
}

impl std::error::Error for SessionProblem {}

/// Save the workspace, unless it is empty. An empty workspace leaves the
/// previous file alone, so closing the last window does not erase its tabs.
pub fn save(path: &Path, workspace: &Workspace) -> io::Result<()> {
    if workspace.windows.is_empty() {
        return Ok(());
    }

    let document = document_for(workspace);
    fsutil::save_atomic(path, &document.to_string())
}

/// Load the workspace. A missing file gives one window at home with no
/// problem; an unparsable file or another version gives one window at home and
/// one problem. The caller copies such a file with [`preserve_bad`].
pub fn load(
    path: impl AsRef<Path>,
    home: &Path,
    exists: impl Fn(&Path) -> bool,
) -> (Workspace, Vec<SessionProblem>) {
    let path = path.as_ref();
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (
                Workspace::restore(home.to_path_buf(), one_window_at_home(home)).0,
                Vec::new(),
            );
        }
        Err(error) => {
            return (
                fresh_workspace(home),
                vec![SessionProblem::Read {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                }],
            );
        }
    };

    let document = match Document::parse(text.as_str()) {
        Ok(document) => document,
        Err(error) => {
            return (
                fresh_workspace(home),
                vec![SessionProblem::Parse {
                    path: path.to_path_buf(),
                    message: error.message().to_string(),
                }],
            );
        }
    };

    let root = document.as_table();
    let version = root.get("version").and_then(Item::as_integer);
    if version != Some(SESSION_VERSION) {
        return (
            fresh_workspace(home),
            vec![SessionProblem::UnsupportedVersion {
                path: path.to_path_buf(),
                version,
            }],
        );
    }

    let mut data = RestoreData {
        focused_window: root
            .get("focused_window")
            .and_then(Item::as_integer)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(0),
        recent_dirs: read_recent_dirs(root.get("recent_dirs")),
        windows: Vec::new(),
    };

    if let Some(windows) = root.get("window").and_then(Item::as_array_of_tables) {
        for window in windows.iter() {
            data.windows.push(RestoreWindow {
                pills: read_indices(window.get("pills")),
                focused_tab: window
                    .get("focused_tab")
                    .and_then(Item::as_integer)
                    .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
                    .unwrap_or(0),
                groups: read_groups(window, home),
            });
        }
    }

    let mut problems = Vec::new();
    for window in &mut data.windows {
        for group in &mut window.groups {
            for tab in &mut group.tabs {
                if exists(&tab.folder) {
                    continue;
                }
                let fallback = tab
                    .folder
                    .ancestors()
                    .skip(1)
                    .find(|parent| exists(parent))
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| home.to_path_buf());
                problems.push(SessionProblem::MissingFolder {
                    path: tab.folder.clone(),
                    fallback: fallback.clone(),
                });
                tab.folder = fallback;
            }
        }
    }

    let (workspace, restore_problems) = Workspace::restore(home.to_path_buf(), data);
    problems.extend(restore_problems.into_iter().map(SessionProblem::Restore));
    (workspace, problems)
}

/// Copy a bad session file to `session.toml.bad`, replacing an older copy, and
/// return the copy's path.
pub fn preserve_bad(path: &Path) -> io::Result<PathBuf> {
    let mut name = path
        .file_name()
        .unwrap_or_else(|| OsStr::new(SESSION_FILE))
        .to_os_string();
    name.push(".bad");
    let bad = path.with_file_name(name);
    fs::copy(path, &bad)?;
    Ok(bad)
}

fn fresh_workspace(home: &Path) -> Workspace {
    Workspace::restore(home.to_path_buf(), one_window_at_home(home)).0
}

fn one_window_at_home(home: &Path) -> RestoreData {
    RestoreData {
        focused_window: 0,
        recent_dirs: Vec::new(),
        windows: vec![RestoreWindow {
            pills: vec![0],
            focused_tab: 0,
            groups: vec![RestoreGroup {
                name: None,
                number: 1,
                widths: Vec::new(),
                heights: Vec::new(),
                columns: vec![vec![0]],
                tabs: vec![RestoreTab {
                    folder: home.to_path_buf(),
                    ..RestoreTab::default()
                }],
            }],
        }],
    }
}

// -------------------------------------------------------------------------
// Writing
// -------------------------------------------------------------------------

fn document_for(workspace: &Workspace) -> DocumentMut {
    let mut document = DocumentMut::new();
    let root = document.as_table_mut();
    root.insert("version", Item::Value(Value::from(SESSION_VERSION)));
    let focused = workspace
        .focused_window
        .and_then(|id| workspace.windows.iter().position(|window| window.id == id))
        .unwrap_or(0);
    root.insert("focused_window", Item::Value(Value::from(focused as i64)));

    if !workspace.recent_dirs.is_empty() {
        let mut recent = Array::new();
        for folder in &workspace.recent_dirs {
            recent.push(path_value(folder));
        }
        root.insert("recent_dirs", Item::Value(Value::Array(recent)));
    }

    let mut windows = ArrayOfTables::new();
    for window in &workspace.windows {
        windows.push(window_table(window, workspace.home()));
    }
    root.insert("window", Item::ArrayOfTables(windows));
    document
}

/// One window, minus every administrator tab. A window left with no tabs gets
/// one ordinary home tab, the same fallback restore uses for a missing folder.
fn window_table(window: &Window, home: &Path) -> Table {
    let mut table = Table::new();

    let mut saved: Vec<(GroupId, Group)> = Vec::new();
    for group_id in &window.pills {
        let Some(group) = window.groups.get(group_id) else {
            continue;
        };
        if let Some(group) = saved_group(group) {
            saved.push((*group_id, group));
        }
    }
    if saved.is_empty() {
        saved.push((
            GroupId::from_raw(0),
            home_group(
                home,
                window.groups.values().next().map(|g| g.number).unwrap_or(1),
            ),
        ));
    }

    let group_positions: BTreeMap<GroupId, usize> = saved
        .iter()
        .enumerate()
        .map(|(index, (id, _))| (*id, index))
        .collect();
    let mut pills = Array::new();
    for (group_id, _) in &saved {
        pills.push(Value::from(
            group_positions.get(group_id).copied().unwrap_or(0) as i64,
        ));
    }
    table.insert("pills", Item::Value(Value::Array(pills)));

    let flat: Vec<TabId> = saved
        .iter()
        .flat_map(|(_, group)| group.tabs.iter().map(|tab| tab.id))
        .collect();
    let focused = flat
        .iter()
        .position(|tab| *tab == window.focused_tab)
        .unwrap_or(0);
    table.insert("focused_tab", Item::Value(Value::from(focused as i64)));

    let mut groups = ArrayOfTables::new();
    for (_, group) in &saved {
        groups.push(group_table(group));
    }
    table.insert("group", Item::ArrayOfTables(groups));
    table
}

/// A group without its administrator tabs. Empty groups disappear.
fn saved_group(group: &Group) -> Option<Group> {
    if group.tabs.iter().all(|tab| !tab.admin) {
        return Some(group.clone());
    }
    let mut saved = group.clone();
    saved.tabs.retain(|tab| !tab.admin);
    if saved.tabs.is_empty() {
        return None;
    }
    let ids: Vec<TabId> = saved.tabs.iter().map(|tab| tab.id).collect();
    saved.layout = SplitLayout::with_columns(crate::workspace::initial_columns(&ids));
    Some(saved)
}

fn home_group(home: &Path, number: u32) -> Group {
    let id = TabId::from_raw(0);
    let tab = Tab {
        id,
        folder: home.to_path_buf(),
        back: Vec::new(),
        forward: Vec::new(),
        selection: FileSelection::default(),
        scroll_anchor: None,
        admin: false,
    };
    Group {
        id: GroupId::from_raw(0),
        tabs: vec![tab],
        layout: SplitLayout::single(id),
        name: None,
        number,
    }
}

fn group_table(group: &Group) -> Table {
    let mut table = Table::new();
    if let Some(name) = &group.name {
        table.insert("name", Item::Value(Value::from(name.clone())));
    }
    table.insert("number", Item::Value(Value::from(i64::from(group.number))));
    // P2bp: one width per column, "default" or design px, in Gimbal Text's
    // format. 0.2.2's `width_permille` is no longer written.
    let mut widths = Array::new();
    for width in &group.layout.widths {
        widths.push(width_value(*width));
    }
    table.insert("widths", Item::Value(Value::Array(widths)));

    let mut heights = Array::new();
    for column in &group.layout.heights {
        heights.push(heights_value(column));
    }
    table.insert("heights", Item::Value(Value::Array(heights)));

    let tab_positions: BTreeMap<TabId, usize> = group
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| (tab.id, index))
        .collect();
    let mut columns = Array::new();
    for column in &group.layout.columns {
        let mut indices = Array::new();
        for tab_id in column {
            indices.push(Value::from(
                tab_positions.get(tab_id).copied().unwrap_or(0) as i64
            ));
        }
        columns.push(Value::Array(indices));
    }
    table.insert("columns", Item::Value(Value::Array(columns)));

    let mut tabs = ArrayOfTables::new();
    for tab in &group.tabs {
        tabs.push(tab_table(tab));
    }
    table.insert("tab", Item::ArrayOfTables(tabs));
    table
}

fn tab_table(tab: &Tab) -> Table {
    let mut table = Table::new();
    table.insert("folder", Item::Value(path_value(&tab.folder)));

    let mut back = Array::new();
    for folder in &tab.back {
        back.push(path_value(folder));
    }
    table.insert("back", Item::Value(Value::Array(back)));

    let mut forward = Array::new();
    for folder in &tab.forward {
        forward.push(path_value(folder));
    }
    table.insert("forward", Item::Value(Value::Array(forward)));

    let mut names = Array::new();
    for name in &tab.selection.names {
        names.push(os_value(name));
    }
    table.insert("selection_names", Item::Value(Value::Array(names)));
    if let Some(focused) = &tab.selection.focused {
        table.insert("selection_focused", Item::Value(os_value(focused)));
    }
    if let Some(anchor) = &tab.selection.anchor {
        table.insert("selection_anchor", Item::Value(os_value(anchor)));
    }
    if let Some(anchor) = &tab.scroll_anchor {
        table.insert("scroll_anchor", Item::Value(os_value(anchor)));
    }

    table
}

fn width_value(width: Width) -> Value {
    match width {
        Width::Default => Value::from("default"),
        Width::Hand(value) => Value::from(i64::from(value)),
    }
}

fn heights_value(heights: &Heights) -> Value {
    match heights {
        Heights::Default => Value::from("default"),
        Heights::Hand(values) => {
            let mut array = Array::new();
            for value in values {
                array.push(Value::from(i64::from(*value)));
            }
            Value::Array(array)
        }
    }
}

fn path_value(path: &Path) -> Value {
    os_value(path.as_os_str())
}

fn os_value(value: &OsStr) -> Value {
    match value.to_str() {
        Some(text) => Value::from(text.to_string()),
        None => bytes_value(value.as_bytes()),
    }
}

fn bytes_value(bytes: &[u8]) -> Value {
    let mut table = InlineTable::new();
    let mut array = Array::new();
    for byte in bytes {
        array.push(Value::from(i64::from(*byte)));
    }
    table.insert("bytes", Value::Array(array));
    Value::InlineTable(table)
}

// -------------------------------------------------------------------------
// Reading
// -------------------------------------------------------------------------

fn read_groups(table: &Table, home: &Path) -> Vec<RestoreGroup> {
    let Some(groups) = table.get("group").and_then(Item::as_array_of_tables) else {
        return Vec::new();
    };

    groups
        .iter()
        .enumerate()
        .map(|(index, group)| RestoreGroup {
            name: group.get("name").and_then(Item::as_str).map(str::to_string),
            number: group
                .get("number")
                .and_then(Item::as_integer)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(index as u32 + 1),
            // A 0.2.2 session has `width_permille` instead: it loads as
            // default widths, and its old share is dropped once (P2bp).
            widths: read_widths(group.get("widths")),
            heights: read_heights(group.get("heights")),
            columns: read_columns(group.get("columns")),
            tabs: group
                .get("tab")
                .and_then(Item::as_array_of_tables)
                .map(|tabs| tabs.iter().map(|tab| read_tab(tab, home)).collect())
                .unwrap_or_default(),
        })
        .collect()
}

fn read_tab(table: &Table, home: &Path) -> RestoreTab {
    let folder = table
        .get("folder")
        .and_then(Item::as_value)
        .and_then(read_os)
        .map(PathBuf::from)
        .unwrap_or_else(|| home.to_path_buf());

    let back = read_paths(table.get("back"));
    let forward = read_paths(table.get("forward"));
    let names = table
        .get("selection_names")
        .and_then(Item::as_array)
        .map(|array| array.iter().filter_map(read_os).collect())
        .unwrap_or_default();

    RestoreTab {
        folder,
        back,
        forward,
        selection: FileSelection {
            names,
            focused: table
                .get("selection_focused")
                .and_then(Item::as_value)
                .and_then(read_os),
            anchor: table
                .get("selection_anchor")
                .and_then(Item::as_value)
                .and_then(read_os),
        },
        scroll_anchor: table
            .get("scroll_anchor")
            .and_then(Item::as_value)
            .and_then(read_os),
    }
}

fn read_paths(item: Option<&Item>) -> Vec<PathBuf> {
    item.and_then(Item::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(read_os)
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The shared Recent Directories list. A missing or non-array field is empty;
/// each malformed element is skipped without affecting the rest of the file.
fn read_recent_dirs(item: Option<&Item>) -> Vec<PathBuf> {
    read_paths(item)
}

fn read_heights(item: Option<&Item>) -> Vec<Option<Vec<i32>>> {
    let Some(array) = item.and_then(Item::as_array) else {
        return Vec::new();
    };
    array
        .iter()
        .map(|value| {
            value.as_array().map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_integer)
                    .map(|value| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
                    .collect()
            })
        })
        .collect()
}

// From gimbal-text 65131ff: crates/gt-core/src/session.rs (`read_widths`).
fn read_widths(item: Option<&Item>) -> Vec<Width> {
    let Some(array) = item.and_then(Item::as_array) else {
        return Vec::new();
    };
    array
        .iter()
        .map(|value| {
            value
                .as_integer()
                .map(|value| {
                    Width::Hand(value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
                })
                .unwrap_or(Width::Default)
        })
        .collect()
}

fn read_columns(item: Option<&Item>) -> Vec<Vec<usize>> {
    let Some(array) = item.and_then(Item::as_array) else {
        return Vec::new();
    };
    array
        .iter()
        .map(|value| {
            value
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .map(|value| {
                            value
                                .as_integer()
                                .and_then(|value| usize::try_from(value).ok())
                                .unwrap_or(usize::MAX)
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect()
}

fn read_indices(item: Option<&Item>) -> Vec<usize> {
    item.and_then(Item::as_array)
        .map(|array| {
            array
                .iter()
                .map(|value| {
                    value
                        .as_integer()
                        .and_then(|value| usize::try_from(value).ok())
                        .unwrap_or(usize::MAX)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn read_os(value: &Value) -> Option<OsString> {
    if let Some(text) = value.as_str() {
        return Some(OsString::from(text));
    }

    let table = value.as_inline_table()?;
    let array = table.get("bytes")?.as_array()?;
    let mut bytes = Vec::with_capacity(array.len());
    for byte in array.iter() {
        bytes.push(u8::try_from(byte.as_integer()?).ok()?);
    }
    Some(OsString::from_vec(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = Path::new("/tmp").join(format!(
                "gimbal-p2e-{tag}-{}-{sequence}",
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

    #[derive(Debug, PartialEq, Eq)]
    struct TabView {
        folder: PathBuf,
        back: Vec<PathBuf>,
        forward: Vec<PathBuf>,
        names: BTreeSet<OsString>,
        focused: Option<OsString>,
        anchor: Option<OsString>,
        scroll: Option<OsString>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct GroupView {
        name: Option<String>,
        number: u32,
        widths: Vec<Width>,
        heights: Vec<Heights>,
        columns: Vec<Vec<usize>>,
        tabs: Vec<TabView>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct WindowView {
        groups: Vec<GroupView>,
        focused: usize,
    }

    fn tab_view(tab: &Tab) -> TabView {
        TabView {
            folder: tab.folder.clone(),
            back: tab.back.clone(),
            forward: tab.forward.clone(),
            names: tab.selection.names.clone(),
            focused: tab.selection.focused.clone(),
            anchor: tab.selection.anchor.clone(),
            scroll: tab.scroll_anchor.clone(),
        }
    }

    fn group_view(group: &Group) -> GroupView {
        let positions = |ids: &[TabId]| {
            ids.iter()
                .map(|id| group.tabs.iter().position(|tab| tab.id == *id).unwrap())
                .collect()
        };
        GroupView {
            name: group.name.clone(),
            number: group.number,
            widths: group.layout.widths.clone(),
            heights: group.layout.heights.clone(),
            columns: group
                .layout
                .columns
                .iter()
                .map(|column| positions(column))
                .collect(),
            tabs: group.tabs.iter().map(tab_view).collect(),
        }
    }

    fn view(workspace: &Workspace) -> (Vec<WindowView>, usize) {
        let windows = workspace
            .windows
            .iter()
            .map(|window| {
                let groups = window
                    .pills
                    .iter()
                    .map(|group_id| group_view(&window.groups[group_id]))
                    .collect();
                let focused = window
                    .pills
                    .iter()
                    .flat_map(|group_id| window.groups[group_id].tabs.iter())
                    .position(|tab| tab.id == window.focused_tab)
                    .unwrap_or(0);
                WindowView { groups, focused }
            })
            .collect();
        let focused_window = workspace
            .focused_window
            .and_then(|id| workspace.windows.iter().position(|window| window.id == id))
            .unwrap_or(0);
        (windows, focused_window)
    }

    fn rich_workspace(home: &Path) -> Workspace {
        let mut workspace = Workspace::with_home(home.to_path_buf());
        workspace
            .window_new(Some(home.join("work").join("one")))
            .unwrap();
        for name in ["two", "three", "four"] {
            workspace
                .tab_new(Some(home.join("work").join(name)))
                .unwrap();
        }
        for index in 0..4 {
            workspace.pill_ctrl_click(index).unwrap();
        }
        workspace.group_split().unwrap();
        workspace.group_rename("Build & test").unwrap();
        workspace
            .tab_new(Some(home.join("work").join("notes")))
            .unwrap();

        let history_tab = workspace.focused().unwrap().focused_tab;
        workspace.nav_go(home.join("work").join("a"), None).unwrap();
        workspace.nav_go(home.join("work").join("b"), None).unwrap();
        workspace.nav_back().unwrap();
        workspace.file_click(OsString::from("alpha")).unwrap();
        workspace.file_ctrl_click(OsString::from("beta")).unwrap();
        workspace
            .record_scroll_anchor(Some(OsString::from("beta")))
            .unwrap();

        workspace.pill_click(0).unwrap();
        workspace
            .set_column_heights(0, Heights::Hand(vec![420, 260]))
            .unwrap();
        workspace
            .set_column_heights(1, Heights::Hand(vec![310, 290]))
            .unwrap();
        workspace
            .set_column_widths(vec![Width::Hand(600), Width::Default])
            .unwrap();

        workspace.pill_ctrl_click(0).unwrap();
        workspace.focus_tab(history_tab).unwrap();

        workspace
            .window_new(Some(home.join("work").join("other")))
            .unwrap();
        workspace
    }

    #[test]
    fn session_path_is_a_pure_function_of_xdg_state_home_and_home() {
        let home = Path::new("/home/kyle");
        assert_eq!(
            session_path(Some(Path::new("/tmp/state")), Some(home)),
            Some(PathBuf::from("/tmp/state/gimbal-files/session.toml"))
        );
        assert_eq!(
            session_path(Some(Path::new("relative")), Some(home)),
            Some(PathBuf::from(
                "/home/kyle/.local/state/gimbal-files/session.toml"
            ))
        );
        assert_eq!(
            session_path(None, Some(home)),
            Some(PathBuf::from(
                "/home/kyle/.local/state/gimbal-files/session.toml"
            ))
        );
        assert_eq!(session_path(Some(Path::new("relative")), None), None);
        assert_eq!(session_path(None, None), None);
    }

    #[test]
    fn a_rich_workspace_round_trips() {
        let temp = TempDir::new("rich");
        let home = Path::new("/home/kyle");
        let workspace = rich_workspace(home);
        let path = temp.path().join("session.toml");

        save(&path, &workspace).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("version = 1"));
        assert!(text.contains("[[window]]"));
        assert!(text.contains("[[window.group]]"));
        assert!(text.contains("[[window.group.tab]]"));
        assert!(text.contains("name = \"Build & test\""));
        assert!(text.contains("widths = [600, \"default\"]"));
        assert!(!text.contains("width_permille"));

        if std::env::var_os("GIMBAL_P2E_PRINT").is_some() {
            println!("{text}");
        }

        let (loaded, problems) = load(&path, home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        loaded.check_invariants().unwrap();
        assert_eq!(view(&workspace), view(&loaded));
        assert_eq!(loaded.recent_dirs, workspace.recent_dirs);
        assert_eq!(
            loaded.recent_dirs,
            vec![home.join("work").join("a"), home.join("work").join("b")]
        );

        for window in &loaded.windows {
            assert!(window.selection.selected.iter().all(|selected| !selected));
        }
    }

    /// A workspace whose first group is a split with `columns` columns (P2bp),
    /// hand widths on every other column and hand heights on the first.
    fn columns_workspace(home: &Path, columns: usize) -> Workspace {
        let mut workspace = Workspace::with_home(home.to_path_buf());
        workspace.window_new(Some(home.join("t0"))).unwrap();
        for index in 1..columns * 2 {
            workspace
                .tab_new(Some(home.join(format!("t{index}"))))
                .unwrap();
        }
        workspace.pill_click(0).unwrap();
        workspace.pill_shift_click(columns * 2 - 1).unwrap();
        workspace.group_split().unwrap();
        while workspace
            .focused()
            .and_then(Window::focused_group)
            .map(|group| group.layout.columns.len())
            .unwrap_or(0)
            < columns
        {
            workspace.split_add_column().unwrap();
        }
        let widths = (0..columns)
            .map(|column| {
                if column % 2 == 0 {
                    Width::Hand(440 + column as i32 * 10)
                } else {
                    Width::Default
                }
            })
            .collect();
        workspace.set_column_widths(widths).unwrap();
        let first = workspace
            .focused()
            .unwrap()
            .focused_group()
            .unwrap()
            .layout
            .columns[0]
            .len();
        workspace
            .set_column_heights(
                0,
                Heights::Hand((0..first).map(|row| 300 + row as i32).collect()),
            )
            .unwrap();
        workspace
    }

    #[test]
    fn splits_of_two_three_and_five_columns_round_trip() {
        let temp = TempDir::new("columns");
        let home = Path::new("/home/kyle");
        for columns in [2, 3, 5] {
            let workspace = columns_workspace(home, columns);
            workspace.check_invariants().unwrap();
            let group = workspace
                .focused()
                .unwrap()
                .focused_group()
                .unwrap()
                .clone();
            assert_eq!(group.layout.columns.len(), columns);
            let path = temp.path().join(format!("columns-{columns}.toml"));
            save(&path, &workspace).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("widths = [440, "), "{text}");
            let (loaded, problems) = load(&path, home, |_| true);
            assert!(problems.is_empty(), "{columns} columns: {problems:?}");
            loaded.check_invariants().unwrap();
            assert_eq!(view(&workspace), view(&loaded), "{columns} columns");
        }
    }

    #[test]
    fn a_0_2_2_session_loads_as_two_default_columns_without_a_problem() {
        let temp = TempDir::new("old-session");
        let home = temp.path().to_path_buf();
        let text = format!(
            r#"version = 1
focused_window = 0

[[window]]
pills = [0, 1]
focused_tab = 0

[[window.group]]
number = 1
width_permille = 700
heights = [[420, 260], "default"]
columns = [[0, 2], [1]]

[[window.group.tab]]
folder = "{home}"

[[window.group.tab]]
folder = "{home}"

[[window.group.tab]]
folder = "{home}"

[[window.group]]
number = 2
width_permille = 500
heights = ["default", "default"]
columns = [[0], []]

[[window.group.tab]]
folder = "{home}"
"#,
            home = home.display()
        );
        let path = temp.write("old.toml", &text);
        let (loaded, problems) = load(&path, &home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        loaded.check_invariants().unwrap();
        let window = &loaded.windows[0];
        let split = &window.groups[&window.pills[0]];
        assert_eq!(split.layout.columns.len(), 2);
        assert_eq!(split.layout.columns[0].len(), 2);
        assert_eq!(split.layout.widths, vec![Width::Default, Width::Default]);
        assert_eq!(split.layout.heights[0], Heights::Hand(vec![420, 260]));
        let single = &window.groups[&window.pills[1]];
        assert_eq!(single.layout.columns.len(), 1);
        assert_eq!(single.layout.widths, vec![Width::Default]);
    }

    #[test]
    fn mismatched_width_and_height_lists_are_padded_or_cut() {
        let temp = TempDir::new("lengths");
        let home = temp.path().to_path_buf();
        let text = format!(
            r#"version = 1
focused_window = 0

[[window]]
pills = [0]
focused_tab = 0

[[window.group]]
number = 1
widths = [500]
heights = ["default", "default", "default", [1, 2]]
columns = [[0], [1], [2]]

[[window.group.tab]]
folder = "{home}"

[[window.group.tab]]
folder = "{home}"

[[window.group.tab]]
folder = "{home}"
"#,
            home = home.display()
        );
        let path = temp.write("lengths.toml", &text);
        let (loaded, problems) = load(&path, &home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        loaded.check_invariants().unwrap();
        let window = &loaded.windows[0];
        let group = &window.groups[&window.pills[0]];
        assert_eq!(
            group.layout.widths,
            vec![Width::Hand(500), Width::Default, Width::Default]
        );
        assert_eq!(group.layout.heights, vec![Heights::Default; 3]);
    }

    #[test]
    fn administrator_tabs_are_never_saved_and_empty_groups_or_windows_fall_back() {
        let temp = TempDir::new("admin-save");
        let home = temp.path().to_path_buf();
        let mut workspace = Workspace::with_home(home.clone());
        workspace.window_new(Some(home.join("mixed"))).unwrap();
        workspace.tab_new(Some(home.join("normal"))).unwrap();
        workspace.tab_new_admin(home.join("admin")).unwrap();
        // Make one tab inside the first split group an administrator tab.
        let window_id = workspace.focused_window.unwrap();
        let window = workspace
            .windows
            .iter_mut()
            .find(|window| window.id == window_id)
            .unwrap();
        let first_group = window.pills[0];
        window
            .groups
            .get_mut(&first_group)
            .unwrap()
            .tabs
            .last_mut()
            .unwrap()
            .admin = true;

        // A window made only of administrator tabs falls back to one home tab.
        workspace.window_new(Some(home.join("admin-only"))).unwrap();
        let only_window = workspace.focused_window.unwrap();
        let window = workspace
            .windows
            .iter_mut()
            .find(|window| window.id == only_window)
            .unwrap();
        for group in window.groups.values_mut() {
            for tab in &mut group.tabs {
                tab.admin = true;
            }
        }

        let path = temp.path().join("session.toml");
        save(&path, &workspace).unwrap();
        let (loaded, problems) = load(&path, &home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        loaded.check_invariants().unwrap();

        assert_eq!(loaded.windows.len(), 2);
        let mixed = &loaded.windows[0];
        assert_eq!(mixed.tab_count(), 1, "the mixed group lost its admin tab");
        assert!(!mixed.tab(mixed.focused_tab).unwrap().admin);
        assert!(loaded.windows.iter().all(|window| {
            window
                .groups
                .values()
                .flat_map(|group| group.tabs.iter())
                .all(|tab| !tab.admin)
        }));
        let fallback = &loaded.windows[1];
        assert_eq!(fallback.tab_count(), 1, "the empty window got a home tab");
        assert_eq!(fallback.tab(fallback.focused_tab).unwrap().folder, home);
    }

    #[test]
    fn an_archive_through_path_round_trips_and_a_missing_one_falls_back() {
        let temp = TempDir::new("archive-restore");
        let home = temp.path().to_path_buf();
        let through = home.join("a.zip/docs/2024");
        let mut workspace = Workspace::with_home(home.clone());
        workspace.window_new(Some(through.clone())).unwrap();

        let path = temp.path().join("session.toml");
        save(&path, &workspace).unwrap();
        let (loaded, problems) = load(&path, &home, |candidate| {
            candidate == home || candidate == through
        });
        assert!(problems.is_empty(), "{problems:?}");
        let window = &loaded.windows[0];
        assert_eq!(window.tab(window.focused_tab).unwrap().folder, through);

        // When the archive is gone the caller's predicate says no; the tab
        // takes the ordinary missing-folder fallback with one problem.
        let (loaded, problems) = load(&path, &home, |candidate| candidate == home);
        assert_eq!(
            problems,
            vec![SessionProblem::MissingFolder {
                path: through,
                fallback: home.clone(),
            }]
        );
        let window = &loaded.windows[0];
        assert_eq!(window.tab(window.focused_tab).unwrap().folder, home);
    }

    #[test]
    fn a_non_utf8_folder_and_file_name_round_trip() {
        let temp = TempDir::new("non-utf8");
        let home = temp.path().to_path_buf();
        let folder = home.join(OsString::from_vec(b"gimbal-\xff".to_vec()));
        let subfolder = folder.join(OsString::from_vec(b"sub-\xfd".to_vec()));
        let name = OsString::from_vec(vec![b'n', 0xfe, b'a']);

        let mut workspace = Workspace::with_home(home.clone());
        workspace.window_new(Some(folder.clone())).unwrap();
        workspace.nav_go(subfolder.clone(), None).unwrap();
        workspace.file_click(name.clone()).unwrap();
        workspace.record_scroll_anchor(Some(name.clone())).unwrap();

        let path = temp.path().join("session.toml");
        save(&path, &workspace).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("bytes = ["));

        let (loaded, problems) = load(&path, &home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        loaded.check_invariants().unwrap();
        assert_eq!(loaded.recent_dirs, vec![subfolder.clone()]);

        let window = &loaded.windows[0];
        let tab = window.tab(window.focused_tab).unwrap();
        assert_eq!(tab.folder, subfolder);
        assert_eq!(tab.back, vec![folder]);
        assert_eq!(tab.selection.names, BTreeSet::from([name.clone()]));
        assert_eq!(tab.selection.focused, Some(name.clone()));
        assert_eq!(tab.selection.anchor, Some(name.clone()));
        assert_eq!(tab.scroll_anchor, Some(name));
    }

    #[test]
    fn recent_dirs_are_optional_and_bad_entries_are_ignored_individually() {
        let temp = TempDir::new("recent");
        let home = temp.path().to_path_buf();
        let path = temp.path().join("session.toml");

        // A workspace without a history writes no field; a missing field
        // loads as an empty list.
        let mut workspace = Workspace::with_home(home.clone());
        workspace.window_new(Some(home.clone())).unwrap();
        save(&path, &workspace).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("recent_dirs"));
        let (loaded, problems) = load(&path, &home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(loaded.recent_dirs.is_empty());

        let first = PathBuf::from("/tmp/gimbal-p2q-recent-a");
        let text = format!(
            r#"version = 1
focused_window = 0
recent_dirs = ["/tmp/gimbal-p2q-recent-a", "relative", 7, {{ foo = 1 }}, "/tmp/gimbal-p2q-recent-a", "/tmp/gimbal-p2q-recent-b", "/tmp/gimbal-p2q-recent-c", "/tmp/gimbal-p2q-recent-d", "/tmp/gimbal-p2q-recent-e", "/tmp/gimbal-p2q-recent-f"]

[[window]]
pills = [0]
focused_tab = 0

[[window.group]]
number = 1
width_permille = 500
heights = ["default", "default"]
columns = [[0], []]

[[window.group.tab]]
folder = "{}"
"#,
            home.display()
        );
        let path = temp.write("filtered.toml", &text);
        // The history is never probed for availability. A tab's folder is.
        let exists = |candidate: &Path| {
            assert_ne!(candidate, first.as_path(), "loading the history probed it");
            true
        };
        let (loaded, problems) = load(&path, &home, exists);
        assert!(problems.is_empty(), "{problems:?}");
        loaded.check_invariants().unwrap();
        assert_eq!(
            loaded.recent_dirs,
            [
                "/tmp/gimbal-p2q-recent-a",
                "/tmp/gimbal-p2q-recent-b",
                "/tmp/gimbal-p2q-recent-c",
                "/tmp/gimbal-p2q-recent-d",
                "/tmp/gimbal-p2q-recent-e",
            ]
            .map(PathBuf::from)
            .to_vec()
        );
    }

    #[test]
    fn a_malformed_recent_field_leaves_the_windows_restorable() {
        let temp = TempDir::new("recent-bad");
        let home = temp.path().to_path_buf();
        let text = format!(
            r#"version = 1
focused_window = 0
recent_dirs = "not a list"

[[window]]
pills = [0]
focused_tab = 0

[[window.group]]
number = 1
width_permille = 500
heights = ["default", "default"]
columns = [[0], []]

[[window.group.tab]]
folder = "{}"
"#,
            home.display()
        );
        let path = temp.write("malformed.toml", &text);

        let (loaded, problems) = load(&path, &home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        loaded.check_invariants().unwrap();
        assert!(loaded.recent_dirs.is_empty());
        assert_eq!(loaded.windows.len(), 1);
        let window = &loaded.windows[0];
        assert_eq!(window.groups[&window.pills[0]].tabs[0].folder, home);
    }

    #[test]
    fn a_missing_file_gives_one_window_at_home_without_a_problem() {
        let temp = TempDir::new("missing");
        let home = temp.path().to_path_buf();
        let path = temp.path().join("session.toml");

        let (workspace, problems) = load(&path, &home, |_| true);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(workspace.windows.len(), 1);
        let window = &workspace.windows[0];
        assert_eq!(window.pills.len(), 1);
        assert_eq!(window.groups[&window.pills[0]].tabs[0].folder, home);
        workspace.check_invariants().unwrap();
    }

    #[test]
    fn an_unparsable_file_gives_one_window_at_home_and_a_problem() {
        let temp = TempDir::new("parse");
        let home = temp.path().to_path_buf();
        let path = temp.write("session.toml", "[window\n");

        let (workspace, problems) = load(&path, &home, |_| true);
        assert!(matches!(
            problems.as_slice(),
            [SessionProblem::Parse { .. }]
        ));
        assert_eq!(workspace.windows.len(), 1);
        let window = &workspace.windows[0];
        assert_eq!(window.groups[&window.pills[0]].tabs[0].folder, home);
        workspace.check_invariants().unwrap();
    }

    #[test]
    fn a_version_2_file_gives_one_window_at_home_and_a_problem() {
        let temp = TempDir::new("version");
        let home = temp.path().to_path_buf();
        let path = temp.write("session.toml", "version = 2\n");

        let (workspace, problems) = load(&path, &home, |_| true);
        assert!(matches!(
            problems.as_slice(),
            [SessionProblem::UnsupportedVersion {
                version: Some(2),
                ..
            }]
        ));
        assert_eq!(workspace.windows.len(), 1);
        let window = &workspace.windows[0];
        assert_eq!(window.groups[&window.pills[0]].tabs[0].folder, home);
        workspace.check_invariants().unwrap();
    }

    #[test]
    fn preserve_bad_replaces_an_older_copy() {
        let temp = TempDir::new("bad");
        let path = temp.write("session.toml", "the bad session");
        let older = temp.write("session.toml.bad", "an older session");

        let bad = preserve_bad(&path).unwrap();
        assert_eq!(bad, path.with_file_name("session.toml.bad"));
        assert_eq!(bad, older);
        assert_eq!(fs::read_to_string(&bad).unwrap(), "the bad session");
    }

    #[test]
    fn a_missing_folder_falls_back_to_its_parent_then_to_home() {
        let temp = TempDir::new("fallback");
        let home = temp.path().to_path_buf();
        let parent = home.join("parent");
        fs::create_dir_all(&parent).unwrap();

        let first = parent.join("gone").join("deeper");
        let second = PathBuf::from(format!(
            "/nonexistent/gimbal-p2e-{}-missing/child",
            std::process::id()
        ));

        let mut workspace = Workspace::with_home(home.clone());
        workspace.window_new(Some(first.clone())).unwrap();
        workspace.tab_new(Some(second.clone())).unwrap();
        {
            let window = &mut workspace.windows[0];
            let group_id = window.pills[0];
            let group = window.groups.get_mut(&group_id).unwrap();
            group.tabs[0].back = vec![home.join("older")];
        }

        let path = temp.path().join("session.toml");
        save(&path, &workspace).unwrap();

        let exists = |path: &Path| path == parent || path == home;
        let (loaded, problems) = load(&path, &home, exists);
        assert_eq!(
            problems,
            vec![
                SessionProblem::MissingFolder {
                    path: first,
                    fallback: parent.clone()
                },
                SessionProblem::MissingFolder {
                    path: second,
                    fallback: home.clone()
                }
            ]
        );
        loaded.check_invariants().unwrap();

        let window = &loaded.windows[0];
        let first_tab = &window.groups[&window.pills[0]].tabs[0];
        let second_tab = &window.groups[&window.pills[1]].tabs[0];
        assert_eq!(first_tab.folder, parent);
        assert_eq!(first_tab.back, vec![home.join("older")]);
        assert_eq!(second_tab.folder, home);
    }

    #[test]
    fn an_empty_workspace_is_never_saved() {
        let temp = TempDir::new("empty");
        let path = temp.write("session.toml", "the previous session");
        let workspace = Workspace::with_home(temp.path().to_path_buf());

        save(&path, &workspace).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "the previous session");

        let absent = temp.path().join("new-session.toml");
        save(&absent, &workspace).unwrap();
        assert!(!absent.exists());
    }
}
