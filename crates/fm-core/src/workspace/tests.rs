// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for the workspace model.

use super::*;
use std::ffi::OsString;
use std::path::PathBuf;

fn home() -> PathBuf {
    PathBuf::from("/home/kyle")
}

fn workspace() -> Workspace {
    let mut workspace = Workspace::with_home(home());
    workspace
        .window_new(Some(PathBuf::from("/tmp/start")))
        .unwrap();
    workspace
}

fn os(name: &str) -> OsString {
    OsString::from(name)
}

fn folder(name: &str) -> PathBuf {
    PathBuf::from(name)
}

/// Split the first `n` single-tab pills into one group at strip position 0.
fn split_first(workspace: &mut Workspace, n: usize) -> (GroupId, Vec<TabId>) {
    while workspace.focused().unwrap().tab_count() < n {
        workspace
            .tab_new(Some(PathBuf::from("/tmp/extra")))
            .unwrap();
    }
    for index in 0..n {
        workspace.pill_ctrl_click(index).unwrap();
    }
    workspace.group_split().unwrap();
    let window = workspace.focused().unwrap();
    let group_id = window.pills[0];
    let tabs = window.groups[&group_id]
        .tabs
        .iter()
        .map(|tab| tab.id)
        .collect();
    (group_id, tabs)
}

#[test]
fn a_vanished_mount_moves_tabs_and_split_tiles_to_its_nearest_existing_parent() {
    let mut workspace = Workspace::with_home(home());
    workspace
        .window_new(Some(PathBuf::from("/run/media/kyle/USB")))
        .unwrap();
    workspace
        .tab_new(Some(PathBuf::from("/tmp/elsewhere")))
        .unwrap();
    workspace
        .tab_new(Some(PathBuf::from("/run/media/kyle/USB/photos")))
        .unwrap();
    let recent_before = workspace.recent_dirs.clone();
    let (group, tabs) = split_first(&mut workspace, 3);
    let layout_before = workspace.focused().unwrap().groups[&group].layout.clone();
    let back_before = workspace.focused().unwrap().groups[&group].tabs[0]
        .back
        .clone();

    let relocations =
        workspace.relocate_removed_mount(Path::new("/run/media/kyle/USB"), &home(), |path| {
            path == Path::new("/run/media/kyle") || path == Path::new("/")
        });

    assert_eq!(relocations.len(), 2);
    assert!(relocations.iter().all(|moved| {
        moved.to == Path::new("/run/media/kyle") && moved.from.starts_with("/run/media/kyle/USB")
    }));
    let window = workspace.focused().unwrap();
    assert_eq!(window.groups[&group].layout, layout_before);
    assert_eq!(
        window.groups[&group]
            .tabs
            .iter()
            .map(|tab| tab.id)
            .collect::<Vec<_>>(),
        tabs,
        "the tab strip and split slots keep their place"
    );
    assert_eq!(
        window.groups[&group].tabs[0].back, back_before,
        "history keeps the old paths"
    );
    assert_eq!(workspace.recent_dirs, recent_before);
    assert!(
        window.groups[&group]
            .tabs
            .iter()
            .find(|tab| tab.folder == Path::new("/tmp/elsewhere"))
            .is_some()
    );
    workspace.check_invariants().unwrap();
}

#[test]
fn a_vanished_mount_falls_back_to_home_and_moves_tabs_in_every_window() {
    let mut workspace = Workspace::with_home(home());
    workspace
        .window_new(Some(PathBuf::from("/run/media/kyle/USB")))
        .unwrap();
    let first_window = workspace.focused().unwrap().id;
    workspace
        .window_new(Some(PathBuf::from("/run/media/kyle/USB/notes")))
        .unwrap();
    let second_window = workspace.focused().unwrap().id;
    assert_ne!(first_window, second_window);

    let relocations =
        workspace.relocate_removed_mount(Path::new("/run/media/kyle/USB"), &home(), |path| {
            path == Path::new("/home/kyle")
        });

    assert_eq!(relocations.len(), 2);
    assert!(
        relocations.iter().all(|moved| moved.to == home()),
        "home is the fallback when no parent exists"
    );
    assert_eq!(
        relocations
            .iter()
            .map(|moved| moved.window)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([first_window, second_window])
    );
    for window in &workspace.windows {
        for group in window.groups.values() {
            for tab in &group.tabs {
                assert_eq!(tab.folder, home());
            }
        }
    }
    assert_eq!(
        workspace.focused().unwrap().id,
        second_window,
        "relocation does not change focus"
    );
    workspace.check_invariants().unwrap();
}

#[test]
fn root_and_unrelated_folders_are_never_relocated() {
    let mut workspace = workspace();
    let before = workspace.focused().unwrap().clone();
    let relocations =
        workspace.relocate_removed_mount(Path::new("/run/media/kyle/USB"), &home(), |_| true);
    assert!(relocations.is_empty());
    assert_eq!(workspace.focused().unwrap(), &before);

    let root = workspace.relocate_removed_mount(Path::new("/"), &home(), |_| true);
    assert!(root.is_empty(), "the root filesystem is never relocated");
}

#[test]
fn ids_are_stable_and_never_reused() {
    let mut workspace = workspace();
    let first_window = workspace.focused().unwrap().id;
    let first_group = workspace.focused().unwrap().pills[0];
    let first_tab = workspace.focused().unwrap().focused_tab;

    assert_eq!(first_window.raw(), 1);
    assert_eq!(first_group.raw(), 2);
    assert_eq!(first_tab.raw(), 3);

    let added = workspace.tab_new(None).unwrap();
    let added_tab = workspace.focused().unwrap().focused_tab;
    assert!(matches!(
        added.as_slice(),
        [Event::TabAdded { tab, .. }, Event::FocusChanged { .. }] if *tab == added_tab
    ));
    assert!(added_tab.raw() > first_tab.raw());

    workspace.focus_tab(first_tab).unwrap();
    workspace.tab_close().unwrap();
    let replacement = workspace.tab_new(None).unwrap();
    let replacement_tab = workspace.focused().unwrap().focused_tab;
    assert!(replacement_tab.raw() > added_tab.raw());
    assert!(matches!(
        replacement.first(),
        Some(Event::TabAdded { tab, .. }) if *tab == replacement_tab
    ));

    let second_window = workspace.window_new(None).unwrap();
    assert!(matches!(
        second_window.first(),
        Some(Event::WindowOpened(_))
    ));
    workspace.check_invariants().unwrap();
}

#[test]
fn a_fresh_workspace_has_one_focused_tab_and_holds_the_invariants() {
    let workspace = workspace();
    workspace.check_invariants().unwrap();
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 1);
    assert_eq!(window.tab_count(), 1);
    assert_eq!(window.groups[&window.pills[0]].tabs.len(), 1);
    assert_eq!(
        window.groups[&window.pills[0]].label(),
        "Group 1".to_string()
    );
}

#[test]
fn window_new_opens_a_tab_and_focuses_it() {
    let mut workspace = Workspace::with_home(home());
    let events = workspace
        .window_new(Some(PathBuf::from("/tmp/opened")))
        .unwrap();
    assert!(matches!(events[0], Event::WindowOpened(_)));
    assert!(matches!(events[1], Event::TabAdded { index: 0, .. }));
    assert!(matches!(events[2], Event::FocusChanged { .. }));

    let window = workspace.focused().unwrap();
    assert_eq!(window.tab_count(), 1);
    assert_eq!(
        window.groups[&window.pills[0]].tabs[0].folder,
        folder("/tmp/opened")
    );
}

#[test]
fn closing_a_window_focuses_another_and_the_last_says_so() {
    let mut workspace = workspace();
    workspace.window_new(None).unwrap();
    let first = workspace.windows[0].id;

    let events = workspace.window_close().unwrap();
    assert!(matches!(events[0], Event::WindowClosed(_)));
    assert!(matches!(events[1], Event::WindowFocused(id) if id == first));
    assert!(matches!(events[2], Event::FocusChanged { window, .. } if window == first));
    assert_eq!(workspace.focused_window, Some(first));

    let events = workspace.window_close().unwrap();
    assert!(matches!(events[0], Event::WindowClosed(_)));
    assert_eq!(events[1], Event::LastWindowClosed);
    assert!(workspace.windows.is_empty());
    assert_eq!(workspace.focused_window, None);
}

#[test]
fn focus_window_moves_the_focus_and_refuses_an_unknown_id() {
    let mut workspace = workspace();
    let first = workspace.windows[0].id;
    workspace.window_new(None).unwrap();
    let second = workspace.windows[1].id;
    assert_eq!(workspace.focused_window, Some(second));

    let events = workspace.focus_window(first).unwrap();
    assert_eq!(events, vec![Event::WindowFocused(first)]);
    assert_eq!(workspace.focused_window, Some(first));

    // Focusing the window that already has the focus changes nothing.
    assert!(workspace.focus_window(first).unwrap().is_empty());
    assert_eq!(workspace.focused_window, Some(first));

    let unknown = WindowId::from_raw(999);
    assert_eq!(
        workspace.focus_window(unknown),
        Err(WorkspaceError::NoSuchWindow(unknown))
    );
    assert_eq!(workspace.focused_window, Some(first));
    workspace.check_invariants().unwrap();
}

#[test]
fn tab_new_opens_after_the_focused_pill_at_home() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/a"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/b"))).unwrap();

    workspace.pill_click(0).unwrap();
    let events = workspace.tab_new(None).unwrap();
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 4);
    assert!(matches!(events[0], Event::TabAdded { index: 1, .. }));
    let opened = window.pills[1];
    let tab = &window.groups[&opened].tabs[0];
    assert_eq!(tab.folder, home(), "a folderless tab opens home");
    assert_ne!(
        tab.folder,
        folder("/tmp/start"),
        "not the pill it came from"
    );
    assert_eq!(tab.id, window.focused_tab);
    workspace.check_invariants().unwrap();
}

#[test]
fn tab_new_with_a_folder_opens_that_folder_from_a_tab_elsewhere() {
    let mut workspace = workspace();
    workspace.pill_click(0).unwrap();
    let events = workspace.tab_new(Some(folder("/tmp/elsewhere"))).unwrap();
    let window = workspace.focused().unwrap();
    assert!(matches!(events[0], Event::TabAdded { index: 1, .. }));
    let opened = window.pills[1];
    let tab = &window.groups[&opened].tabs[0];
    assert_eq!(tab.folder, folder("/tmp/elsewhere"));
    assert_eq!(tab.id, window.focused_tab);
    assert!(!tab.admin);
    workspace.check_invariants().unwrap();
}

#[test]
fn tab_new_without_a_folder_from_an_admin_tab_is_ordinary_at_home() {
    // P2ap: Ctrl+T in an administrator tab is an ordinary tab at home.
    let mut workspace = workspace();
    workspace.tab_new_admin(folder("/etc")).unwrap();
    let admin = workspace.focused().unwrap().focused_tab;
    assert!(workspace.focused().unwrap().tab(admin).unwrap().admin);

    workspace.tab_new(None).unwrap();
    let window = workspace.focused().unwrap();
    let fresh = window.tab(window.focused_tab).unwrap();
    assert_eq!(fresh.folder, home());
    assert!(
        !fresh.admin,
        "a folderless tab is never an administrator one"
    );
    assert!(
        window.tab(admin).unwrap().admin,
        "the administrator tab it came from is untouched"
    );
    workspace.check_invariants().unwrap();
}

#[test]
fn tab_new_in_an_empty_workspace_uses_home() {
    let mut workspace = Workspace::with_home(home());
    let events = workspace.tab_new(None).unwrap();
    assert!(matches!(events[0], Event::WindowOpened(_)));
    let window = workspace.focused().unwrap();
    assert_eq!(window.groups[&window.pills[0]].tabs[0].folder, home());
}

#[test]
fn tab_focus_rejects_an_index_past_the_end_and_changes_nothing() {
    let mut workspace = workspace();
    workspace.tab_new(None).unwrap();
    let before = workspace.clone();
    let error = workspace.tab_focus(2).unwrap_err();
    assert_eq!(error, WorkspaceError::IndexOutOfRange { index: 2, len: 2 });
    assert_eq!(workspace, before);
}

#[test]
fn tab_move_reorders_pills_and_rejects_bad_indices() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/a"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/b"))).unwrap();
    let ids: Vec<TabId> = workspace
        .focused()
        .unwrap()
        .pills
        .iter()
        .map(|group| workspace.focused().unwrap().groups[group].tabs[0].id)
        .collect();

    let events = workspace.tab_move(0, 2).unwrap();
    assert!(matches!(events[0], Event::PillMoved { from: 0, to: 2, .. }));
    let window = workspace.focused().unwrap();
    let moved: Vec<TabId> = window
        .pills
        .iter()
        .map(|group| window.groups[group].tabs[0].id)
        .collect();
    assert_eq!(moved, vec![ids[1], ids[2], ids[0]]);
    assert_eq!(window.focused_tab, ids[0]);

    let before = workspace.clone();
    assert_eq!(
        workspace.tab_move(0, 3).unwrap_err(),
        WorkspaceError::IndexOutOfRange { index: 3, len: 3 }
    );
    assert_eq!(workspace, before);
}

#[test]
fn group_split_inserts_at_the_first_selected_pill() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/a"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/b"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/c"))).unwrap();
    let before = {
        let window = workspace.focused().unwrap();
        vec![
            window.groups[&window.pills[0]].tabs[0].id,
            window.groups[&window.pills[1]].tabs[0].id,
            window.groups[&window.pills[2]].tabs[0].id,
            window.groups[&window.pills[3]].tabs[0].id,
        ]
    };

    workspace.pill_ctrl_click(1).unwrap();
    workspace.pill_ctrl_click(2).unwrap();
    workspace.group_split().unwrap();

    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 3);
    assert_eq!(window.groups[&window.pills[0]].tabs[0].id, before[0]);
    let split = &window.groups[&window.pills[1]];
    let split_tabs: Vec<TabId> = split.tabs.iter().map(|tab| tab.id).collect();
    assert_eq!(split_tabs, vec![before[1], before[2]]);
    assert_eq!(window.groups[&window.pills[2]].tabs[0].id, before[3]);
    assert_eq!(window.focused_tab, before[1]);
}

#[test]
fn group_open_inserts_after_the_focused_pill_and_focuses_the_first_folder() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/second"))).unwrap();
    workspace.pill_click(0).unwrap();
    let window_id = workspace.windows[0].id;

    let events = workspace
        .group_open(vec![folder("/tmp/one"), folder("/tmp/two")])
        .unwrap();
    assert!(matches!(events[0], Event::TabAdded { window, index: 1, .. } if window == window_id));
    assert!(
        events.iter().any(
            |event| matches!(event, Event::GroupFormed { window, .. } if *window == window_id)
        )
    );
    assert!(
        events.iter().any(
            |event| matches!(event, Event::FocusChanged { window, .. } if *window == window_id)
        )
    );

    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 3);
    assert_eq!(window.selection.selected, vec![false, false, false]);
    let group = &window.groups[&window.pills[1]];
    assert_eq!(group.tabs.len(), 2);
    let one = group
        .tabs
        .iter()
        .find(|tab| tab.folder == folder("/tmp/one"))
        .unwrap()
        .id;
    let two = group
        .tabs
        .iter()
        .find(|tab| tab.folder == folder("/tmp/two"))
        .unwrap()
        .id;
    assert_eq!(group.layout.columns, initial_columns(&[one, two]));
    assert_eq!(window.focused_tab, one);
    assert_eq!(window.focused_tab_ref().unwrap().folder, folder("/tmp/one"));
    workspace.check_invariants().unwrap();
}

#[test]
fn group_open_with_four_folders_builds_the_split_layout() {
    let mut workspace = workspace();
    let paths = ["/tmp/a", "/tmp/b", "/tmp/c", "/tmp/d"].map(folder);
    let events = workspace.group_open(paths.to_vec()).unwrap();
    assert!(matches!(events[0], Event::TabAdded { index: 1, .. }));

    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 2);
    let group = &window.groups[&window.pills[1]];
    assert_eq!(group.tabs.len(), 4);
    let input_ids: Vec<TabId> = paths
        .iter()
        .map(|path| {
            group
                .tabs
                .iter()
                .find(|tab| &tab.folder == path)
                .unwrap()
                .id
        })
        .collect();
    assert_eq!(group.layout.columns, initial_columns(&input_ids));
    assert_eq!(column_counts(&group.layout.columns), vec![2, 2]);
    assert_eq!(window.focused_tab, input_ids[0]);
    assert_eq!(window.focused_tab_ref().unwrap().folder, paths[0]);
    workspace.check_invariants().unwrap();
}

#[test]
fn group_open_collapses_exact_duplicates_keeping_the_first() {
    let mut workspace = workspace();
    let (a, b, c) = (folder("/tmp/a"), folder("/tmp/b"), folder("/tmp/c"));
    let events = workspace
        .group_open(vec![a.clone(), b.clone(), a.clone(), c.clone()])
        .unwrap();
    assert!(matches!(events[0], Event::TabAdded { index: 1, .. }));

    let window = workspace.focused().unwrap();
    let group = &window.groups[&window.pills[1]];
    assert_eq!(group.tabs.len(), 3);
    let input_ids: Vec<TabId> = [a, b, c]
        .iter()
        .map(|path| {
            group
                .tabs
                .iter()
                .find(|tab| &tab.folder == path)
                .unwrap()
                .id
        })
        .collect();
    assert_eq!(group.layout.columns, initial_columns(&input_ids));
    assert_eq!(window.focused_tab, input_ids[0]);
}

#[test]
fn group_open_refuses_fewer_than_two_folders_and_changes_nothing() {
    let mut workspace = workspace();
    let before = workspace.clone();
    assert_eq!(
        workspace.group_open(vec![folder("/tmp/one")]).unwrap_err(),
        WorkspaceError::NotEnoughTabs { selected: 1 }
    );
    assert_eq!(workspace, before);
    assert_eq!(
        workspace.group_open(Vec::new()).unwrap_err(),
        WorkspaceError::NotEnoughTabs { selected: 0 }
    );
    assert_eq!(
        workspace
            .group_open(vec![folder("/tmp/a"), folder("/tmp/a")])
            .unwrap_err(),
        WorkspaceError::NotEnoughTabs { selected: 1 }
    );
    assert_eq!(workspace, before);
}

#[test]
fn group_open_with_no_window_opens_one_holding_the_group() {
    let mut workspace = Workspace::with_home(home());
    let paths = ["/tmp/a", "/tmp/b", "/tmp/c"].map(folder);
    let events = workspace.group_open(paths.to_vec()).unwrap();
    assert!(matches!(events[0], Event::WindowOpened(_)));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::GroupFormed { .. }))
    );

    let window = workspace.focused().unwrap();
    assert_eq!(workspace.windows.len(), 1);
    assert_eq!(window.pills.len(), 1);
    assert_eq!(window.selection.selected, vec![false]);
    let group = &window.groups[&window.pills[0]];
    assert_eq!(group.tabs.len(), 3);
    assert_eq!(group.number, 1);
    assert!(group.is_split());
    let input_ids: Vec<TabId> = paths
        .iter()
        .map(|path| {
            group
                .tabs
                .iter()
                .find(|tab| &tab.folder == path)
                .unwrap()
                .id
        })
        .collect();
    assert_eq!(group.layout.columns, initial_columns(&input_ids));
    assert_eq!(window.focused_tab, input_ids[0]);
    workspace.check_invariants().unwrap();
}

#[test]
fn group_open_clears_an_existing_pill_selection() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/a"))).unwrap();
    workspace.pill_ctrl_click(1).unwrap();
    workspace.pill_ctrl_click(0).unwrap();

    let events = workspace
        .group_open(vec![folder("/tmp/one"), folder("/tmp/two")])
        .unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::SelectionChanged { .. }))
    );
    let window = workspace.focused().unwrap();
    assert_eq!(window.selection.selected, vec![false, false, false]);
    assert_eq!(window.selection.anchor, 1);
}

#[test]
fn tab_new_opens_after_a_group_pill_and_not_inside_it() {
    let mut workspace = workspace();
    let (group_id, tabs) = split_first(&mut workspace, 2);
    let tab_count = workspace.focused().unwrap().tab_count();

    workspace.tab_new(Some(folder("/tmp/after-group"))).unwrap();
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 2);
    assert_eq!(window.pills[0], group_id);
    assert_eq!(window.groups[&group_id].tabs.len(), 2);
    assert_eq!(window.tab_count(), tab_count + 1);
    assert_eq!(window.groups[&group_id].tabs[0].id, tabs[0]);
    assert_eq!(
        window.groups[&window.pills[1]].tabs[0].folder,
        folder("/tmp/after-group")
    );
    assert_eq!(
        window.groups[&window.pills[1]].tabs[0].id,
        window.focused_tab
    );
}

#[test]
fn closing_the_last_pill_opens_home_and_keeps_the_window() {
    let mut workspace = workspace();
    let window_id = workspace.windows[0].id;
    let old_tab = workspace.windows[0].focused_tab;
    let events = workspace.tab_close().unwrap();
    assert!(matches!(events[0], Event::TabClosed { tab, .. } if tab == old_tab));
    assert!(matches!(events[1], Event::TabAdded { window, index: 0, .. } if window == window_id));
    assert!(matches!(events[2], Event::FocusChanged { window, .. } if window == window_id));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::WindowClosed(_) | Event::LastWindowClosed))
    );

    let window = &workspace.windows[0];
    assert_eq!(workspace.windows.len(), 1);
    assert_eq!(window.pills.len(), 1);
    assert_eq!(window.selection.selected, vec![false]);
    let tab = window.focused_tab_ref().unwrap();
    assert_ne!(tab.id, old_tab);
    assert_eq!(tab.folder, workspace.home().to_path_buf());
}

#[test]
fn closing_every_selected_pill_opens_home() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/second"))).unwrap();
    workspace.pill_shift_click(0).unwrap();
    let events = workspace.tab_close_selected().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::WindowClosed(_) | Event::LastWindowClosed))
    );
    let window = &workspace.windows[0];
    assert_eq!(window.pills.len(), 1);
    assert_eq!(window.selection.selected, vec![false]);
    assert_eq!(
        window.focused_tab_ref().unwrap().folder,
        workspace.home().to_path_buf()
    );
}

#[test]
fn focus_after_a_close_goes_right_else_left() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/a"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/b"))).unwrap();
    workspace.pill_click(1).unwrap();

    workspace.tab_close().unwrap();
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 2);
    assert_eq!(
        window.groups[&window.pills[1]].tabs[0].folder,
        folder("/tmp/b")
    );

    workspace.tab_close().unwrap();
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 1);
    assert_eq!(
        window.groups[&window.pills[0]].tabs[0].folder,
        folder("/tmp/start")
    );
}

#[test]
fn closing_a_tab_inside_a_group_focuses_the_next_tile_else_the_previous() {
    let mut workspace = workspace();
    let (_, tabs) = split_first(&mut workspace, 4);
    // The group's tabs are in column order: left [0, 2], right [1, 3].

    workspace.focus_tab(tabs[1]).unwrap();
    workspace.tab_close().unwrap();
    let group = &workspace.focused().unwrap().groups[&workspace.focused().unwrap().pills[0]];
    assert_eq!(group.tabs.len(), 3);
    assert_eq!(workspace.focused().unwrap().focused_tab, tabs[2]);

    workspace.focus_tab(tabs[3]).unwrap();
    workspace.tab_close().unwrap();
    let window = workspace.focused().unwrap();
    let group = &window.groups[&window.pills[0]];
    assert_eq!(group.tabs.len(), 2);
    assert_eq!(window.focused_tab, tabs[2]);
}

#[test]
fn closing_two_tiles_from_a_three_plus_three_group_rebalances_to_two_plus_two() {
    let mut workspace = workspace();
    let (_, tabs) = split_first(&mut workspace, 6);
    // Column order for six: left [0, 2, 4], right [1, 3, 5].

    workspace.focus_tab(tabs[5]).unwrap();
    workspace.tab_close().unwrap();
    let window = workspace.focused().unwrap();
    let group = &window.groups[&window.pills[0]];
    assert_eq!(column_counts(&group.layout.columns), vec![3, 2]);

    workspace.focus_tab(tabs[3]).unwrap();
    workspace.tab_close().unwrap();
    let window = workspace.focused().unwrap();
    let group = &window.groups[&window.pills[0]];
    assert_eq!(column_counts(&group.layout.columns), vec![2, 2]);
    assert_eq!(
        group.layout.columns,
        [vec![tabs[0], tabs[1]], vec![tabs[4], tabs[2]]]
    );
}

#[test]
fn a_hand_made_three_plus_one_survives_a_close_from_the_long_column() {
    let mut workspace = workspace();
    let (group_id, tabs) = split_first(&mut workspace, 4);
    // 2 + 2 from the split: left [0, 2], right [1, 3]. Move 3 into the left
    // column's bottom gap to make a hand layout of 3 + 1.
    workspace
        .apply_tile_drop(tabs[3], Drop::Insert { column: 0, row: 2 })
        .unwrap();
    assert_eq!(
        column_counts(
            &workspace.focused().unwrap().groups[&group_id]
                .layout
                .columns
        ),
        vec![3, 1]
    );

    // Close from the long column: 2 + 1 is only one apart, so it stays.
    workspace.focus_tab(tabs[1]).unwrap();
    workspace.tab_close().unwrap();
    assert_eq!(
        column_counts(
            &workspace.focused().unwrap().groups[&group_id]
                .layout
                .columns
        ),
        vec![2, 1]
    );
}

#[test]
fn group_split_merges_selected_groups_and_needs_two_tabs() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/a"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/b"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/c"))).unwrap();
    let (first_group, first_tabs) = split_first(&mut workspace, 2);
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 3);
    assert!(window.groups[&first_group].is_split());
    let single_tab = window.groups[&window.pills[1]].tabs[0].id;
    let last_tab = window.groups[&window.pills[2]].tabs[0].id;

    workspace.pill_ctrl_click(0).unwrap();
    workspace.pill_ctrl_click(1).unwrap();
    let events = workspace.group_split().unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::GroupFormed { .. }))
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::GroupDissolved { .. }))
            .count(),
        2
    );

    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 2);
    let merged = &window.groups[&window.pills[0]];
    let merged_tabs: Vec<TabId> = merged.tabs.iter().map(|tab| tab.id).collect();
    let merged_order = vec![first_tabs[0], first_tabs[1], single_tab];
    let expected_columns = initial_columns(&merged_order);
    assert_eq!(
        merged_tabs,
        expected_columns[0]
            .iter()
            .chain(expected_columns[1].iter())
            .copied()
            .collect::<Vec<_>>()
    );
    assert_eq!(window.focused_tab, first_tabs[0]);
    assert_eq!(merged.layout.columns, expected_columns);
    assert!(window.selection.selected.iter().all(|selected| !selected));

    // One selected tab is not a split.
    workspace.pill_ctrl_click(1).unwrap();
    let before = workspace.clone();
    assert_eq!(
        workspace.group_split().unwrap_err(),
        WorkspaceError::NotEnoughTabs { selected: 1 }
    );
    assert_eq!(workspace, before);
    let _ = last_tab;
}

#[test]
fn group_split_uses_the_lowest_free_number() {
    let mut workspace = workspace();
    workspace.tab_new(None).unwrap();
    workspace.tab_new(None).unwrap();

    workspace.pill_ctrl_click(0).unwrap();
    workspace.pill_ctrl_click(1).unwrap();
    workspace.group_split().unwrap();
    let window = workspace.focused().unwrap();
    let group = &window.groups[&window.pills[0]];
    assert_eq!(group.number, 1);
    assert_eq!(group.title(), "Group 1");
}

#[test]
fn only_split_groups_take_group_numbers() {
    // Claude's P2h review: five single tabs, then a split of the third and
    // fourth pills, was labelled "Group 3" because the singles held 1 and 2.
    let mut workspace = workspace();
    for _ in 0..4 {
        workspace.tab_new(None).unwrap();
    }
    workspace.pill_ctrl_click(2).unwrap();
    workspace.pill_ctrl_click(3).unwrap();
    workspace.group_split().unwrap();
    let window = workspace.focused().unwrap();
    let first = &window.groups[&window.pills[2]];
    assert!(first.is_split());
    assert_eq!(first.title(), "Group 1");

    // A single tab that becomes a split through "Add to Group" takes the next
    // free number among splits: here the focused tab joins pill 0.
    workspace.tab_focus(1).unwrap();
    workspace.group_add_tab(0).unwrap();
    let window = workspace.focused().unwrap();
    let second = &window.groups[&window.pills[0]];
    assert!(second.is_split());
    assert_eq!(second.title(), "Group 2");
    workspace.check_invariants().unwrap();
}

#[test]
fn group_close_closes_every_tab_and_focuses_the_neighbour() {
    let mut workspace = workspace();
    let (_, tabs) = split_first(&mut workspace, 3);
    workspace.tab_new(Some(folder("/tmp/after"))).unwrap();
    workspace.pill_click(0).unwrap();

    let events = workspace.group_close().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::TabClosed { .. }))
            .count(),
        3
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::GroupDissolved { .. }))
    );
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 1);
    assert_eq!(
        window.groups[&window.pills[0]].tabs[0].folder,
        folder("/tmp/after")
    );
    assert_eq!(
        window.focused_tab,
        window.groups[&window.pills[0]].tabs[0].id
    );
    let _ = tabs;
}

#[test]
fn group_rename_trims_and_rejects_an_empty_name() {
    let mut workspace = workspace();
    let group_id = workspace.focused().unwrap().pills[0];
    let events = workspace.group_rename("  Work  ").unwrap();
    assert!(matches!(events[0], Event::GroupRenamed { .. }));
    assert_eq!(
        workspace.focused().unwrap().groups[&group_id].name,
        Some("Work".to_string())
    );
    assert_eq!(
        workspace.focused().unwrap().groups[&group_id].label(),
        "Work".to_string()
    );

    let before = workspace.clone();
    assert_eq!(
        workspace.group_rename("   ").unwrap_err(),
        WorkspaceError::EmptyGroupName
    );
    assert_eq!(workspace, before);
}

#[test]
fn group_add_tab_joins_a_single_pill_into_a_new_split() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/second"))).unwrap();
    let tabs = {
        let window = workspace.focused().unwrap();
        vec![
            window.groups[&window.pills[0]].tabs[0].id,
            window.groups[&window.pills[1]].tabs[0].id,
        ]
    };
    workspace.focus_tab(tabs[1]).unwrap();

    let events = workspace.group_add_tab(0).unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::TabMoved { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::GroupFormed { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::GroupDissolved { .. }))
    );

    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 1);
    let group = &window.groups[&window.pills[0]];
    assert_eq!(group.tabs.len(), 2);
    assert_eq!(group.layout.columns, [vec![tabs[0]], vec![tabs[1]]]);
    assert_eq!(window.focused_tab, tabs[1]);
}

#[test]
fn group_add_tab_uses_the_shorter_column_and_resets_that_columns_heights() {
    let mut workspace = workspace();
    let (group_id, tabs) = split_first(&mut workspace, 4);
    workspace.tab_new(Some(folder("/tmp/outside"))).unwrap();
    let outside = workspace.focused().unwrap().focused_tab;

    workspace.pill_click(0).unwrap();
    workspace
        .set_column_heights(0, Heights::Hand(vec![100, 200]))
        .unwrap();
    workspace.focus_tab(outside).unwrap();

    let events = workspace.group_add_tab(0).unwrap();
    let window = workspace.focused().unwrap();
    let group = &window.groups[&group_id];
    assert_eq!(column_counts(&group.layout.columns), vec![3, 2]);
    assert_eq!(group.layout.heights[0], Heights::Default);
    assert!(group.layout.columns[0].contains(&outside));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::LayoutChanged { group, .. } if *group == group_id))
    );
    let _ = tabs;
}

#[test]
fn tab_close_selected_closes_the_selected_pills_and_focuses_right_else_left() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/a"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/b"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/c"))).unwrap();
    workspace.pill_ctrl_click(1).unwrap();
    workspace.pill_ctrl_click(2).unwrap();

    let events = workspace.tab_close_selected().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::TabClosed { .. }))
            .count(),
        2
    );
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 2);
    assert_eq!(
        window.groups[&window.pills[1]].tabs[0].folder,
        folder("/tmp/c")
    );
    assert_eq!(
        window.focused_tab,
        window.groups[&window.pills[1]].tabs[0].id
    );
    assert!(window.selection.selected.iter().all(|selected| !selected));
}

#[test]
fn tab_open_in_new_window_moves_the_tab_out() {
    let mut workspace = workspace();
    let (group_id, tabs) = split_first(&mut workspace, 2);
    let source_window = workspace.focused().unwrap().id;
    workspace.focus_tab(tabs[0]).unwrap();
    workspace.record_scroll_anchor(Some(os("top"))).unwrap();

    let events = workspace.tab_open_in_new_window().unwrap();
    assert_eq!(workspace.windows.len(), 2);
    let source = workspace
        .windows
        .iter()
        .find(|window| window.id == source_window)
        .unwrap();
    assert_eq!(source.groups[&group_id].tabs.len(), 1);
    assert_eq!(source.groups[&group_id].tabs[0].id, tabs[1]);
    assert_eq!(source.focused_tab, tabs[1]);

    let focused = workspace.focused().unwrap();
    assert_ne!(focused.id, source_window);
    assert_eq!(focused.groups[&focused.pills[0]].tabs[0].id, tabs[0]);
    assert_eq!(
        focused.groups[&focused.pills[0]].tabs[0].scroll_anchor,
        Some(os("top"))
    );
    assert!(matches!(events[0], Event::TabMoved { tab, .. } if tab == tabs[0]));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::WindowOpened(_)))
    );
    assert_eq!(focused.focused_tab, tabs[0]);
    workspace.check_invariants().unwrap();
}

#[test]
fn tab_open_in_own_tab_copies_a_split_tile_after_its_group() {
    let mut workspace = workspace();
    workspace.tab_new(Some(folder("/tmp/one"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/two"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/three"))).unwrap();
    let (source_group, tiles) = split_first(&mut workspace, 3);
    let target = tiles[1];

    // A non-first tile with its own folder, both history stacks and a full
    // selection (names, focused name and Shift anchor).
    workspace.focus_tab(target).unwrap();
    workspace.nav_go(folder("/tmp/history-a"), None).unwrap();
    workspace.nav_go(folder("/tmp/history-b"), None).unwrap();
    workspace.nav_back().unwrap();
    workspace.file_click(os("alpha.txt")).unwrap();
    workspace.file_ctrl_click(os("beta.txt")).unwrap();

    let source_tab = workspace.focused().unwrap().tab(target).unwrap().clone();
    let source_group_before = workspace.focused().unwrap().groups[&source_group].clone();
    let pills_before = workspace.focused().unwrap().pills.clone();
    let source_position = workspace
        .focused()
        .unwrap()
        .pill_index(source_group)
        .unwrap();
    let group_ids: BTreeSet<GroupId> = workspace
        .focused()
        .unwrap()
        .groups
        .keys()
        .copied()
        .collect();
    let tab_ids: BTreeSet<TabId> = workspace
        .focused()
        .unwrap()
        .groups
        .values()
        .flat_map(|group| group.tabs.iter().map(|tab| tab.id))
        .collect();

    // Another tile has focus when the menu asks for this one.
    workspace.focus_tab(tiles[0]).unwrap();
    let events = workspace.tab_open_in_own_tab(target).unwrap();

    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), pills_before.len() + 1);
    let new_group = window.pills[source_position + 1];
    assert!(!group_ids.contains(&new_group), "the group id is fresh");
    let mut expected_pills = pills_before;
    expected_pills.insert(source_position + 1, new_group);
    assert_eq!(
        window.pills, expected_pills,
        "the new pill follows the split"
    );
    let new_tab = window.groups[&new_group].tabs[0].id;
    assert!(!tab_ids.contains(&new_tab), "the tab id is fresh");
    assert_eq!(window.focused_tab, new_tab);
    assert!(!window.groups[&new_group].is_split());

    let copied = &window.groups[&new_group].tabs[0];
    assert_eq!(copied.folder, source_tab.folder);
    assert_eq!(copied.back, source_tab.back);
    assert_eq!(copied.forward, source_tab.forward);
    assert_eq!(copied.selection, source_tab.selection);
    assert_eq!(
        copied.selection.names,
        BTreeSet::from([os("alpha.txt"), os("beta.txt")])
    );
    assert_eq!(copied.selection.focused, Some(os("beta.txt")));
    assert_eq!(copied.selection.anchor, Some(os("alpha.txt")));
    assert_eq!(copied.scroll_anchor, None);
    assert!(!copied.admin);
    assert_eq!(
        window.groups[&source_group], source_group_before,
        "the source group keeps its order, layout, ids, folders and selections"
    );
    assert_eq!(
        events,
        vec![
            Event::TabAdded {
                window: window.id,
                group: new_group,
                tab: new_tab,
                index: source_position + 1,
            },
            Event::FocusChanged {
                window: window.id,
                tab: new_tab,
            },
        ]
    );
    workspace.check_invariants().unwrap();

    // Back and Forward act on the copy alone.
    workspace.nav_back().unwrap();
    let window = workspace.focused().unwrap();
    let copied = window.tab(new_tab).unwrap();
    assert_eq!(copied.folder, folder("/tmp/two"));
    assert!(copied.back.is_empty());
    assert_eq!(
        copied.forward,
        vec![folder("/tmp/history-b"), folder("/tmp/history-a")]
    );
    assert!(copied.selection.names.is_empty());
    assert_eq!(copied.selection.focused, None);
    assert_eq!(copied.selection.anchor, None);
    assert_eq!(window.groups[&source_group], source_group_before);

    workspace.nav_forward().unwrap();
    let window = workspace.focused().unwrap();
    let copied = window.tab(new_tab).unwrap();
    assert_eq!(copied.folder, folder("/tmp/history-a"));
    assert_eq!(copied.back, vec![folder("/tmp/two")]);
    assert_eq!(copied.forward, vec![folder("/tmp/history-b")]);
    assert_eq!(window.groups[&source_group], source_group_before);

    // A selection in the copy leaves the source selection untouched.
    workspace.file_click(os("gamma.txt")).unwrap();
    let window = workspace.focused().unwrap();
    let copied = window.tab(new_tab).unwrap();
    assert_eq!(copied.selection.names, BTreeSet::from([os("gamma.txt")]));
    assert_eq!(copied.selection.focused, Some(os("gamma.txt")));
    assert_eq!(copied.selection.anchor, Some(os("gamma.txt")));
    assert_eq!(
        window.groups[&source_group], source_group_before,
        "selection in the copy does not reach the source"
    );
    workspace.check_invariants().unwrap();
}

#[test]
fn tab_open_in_own_tab_refuses_a_standalone_or_missing_tile_unchanged() {
    let mut workspace = workspace();
    let standalone = workspace.focused().unwrap().focused_tab;
    let standalone_group = workspace
        .focused()
        .unwrap()
        .group_of(standalone)
        .unwrap()
        .id;
    let before = workspace.clone();

    assert_eq!(
        workspace.tab_open_in_own_tab(standalone),
        Err(WorkspaceError::GroupNotSplit(standalone_group))
    );
    assert_eq!(workspace, before, "a standalone tab changes nothing");

    let missing = TabId::from_raw(9999);
    assert_eq!(
        workspace.tab_open_in_own_tab(missing),
        Err(WorkspaceError::NoSuchTab(missing))
    );
    assert_eq!(workspace, before, "a stale menu target changes nothing");
}

#[test]
fn tab_open_in_own_tab_gives_the_copy_normal_access() {
    let mut workspace = workspace();
    workspace.tab_new_admin(folder("/etc")).unwrap();
    let admin_tab = workspace.focused().unwrap().focused_tab;
    workspace.pill_ctrl_click(0).unwrap();
    workspace.pill_ctrl_click(1).unwrap();
    workspace.group_split().unwrap();
    assert!(workspace.focused().unwrap().tab(admin_tab).unwrap().admin);

    let events = workspace.tab_open_in_own_tab(admin_tab).unwrap();
    let new_tab = events
        .iter()
        .find_map(|event| match event {
            Event::TabAdded { tab, .. } => Some(*tab),
            _ => None,
        })
        .expect("the copy's id");

    let window = workspace.focused().unwrap();
    assert!(
        window.tab(admin_tab).unwrap().admin,
        "the source stays admin"
    );
    let copied = window.tab(new_tab).unwrap();
    assert!(!copied.admin, "the copy is a normal tab");
    assert_eq!(copied.folder, folder("/etc"));
    assert_eq!(window.focused_tab, new_tab);
    workspace.check_invariants().unwrap();
}

#[test]
fn nav_go_pushes_history_and_clears_selection_and_anchor() {
    let mut workspace = workspace();
    workspace.file_click(os("keep")).unwrap();
    workspace.file_click(os("keep")).unwrap();
    workspace.record_scroll_anchor(Some(os("keep"))).unwrap();

    let events = workspace.nav_go(folder("/tmp/a"), None).unwrap();
    assert!(matches!(events[0], Event::Navigated { .. }));
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.folder, folder("/tmp/a"));
    assert_eq!(tab.back, vec![folder("/tmp/start")]);
    assert!(tab.forward.is_empty());
    assert!(tab.selection.names.is_empty());
    assert_eq!(tab.selection.focused, None);
    assert_eq!(tab.selection.anchor, None);
    assert_eq!(tab.scroll_anchor, None);

    let before = workspace.clone();
    assert_eq!(
        workspace.nav_go(folder("/tmp/a"), None).unwrap(),
        Vec::new()
    );
    assert_eq!(workspace, before);
}

#[test]
fn nav_go_to_a_file_goes_to_its_folder_and_selects_the_name() {
    let mut workspace = workspace();
    workspace
        .nav_go(folder("/tmp/files"), Some(os("report.pdf")))
        .unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.folder, folder("/tmp/files"));
    assert_eq!(tab.selection.names, BTreeSet::from([os("report.pdf")]));
    assert_eq!(tab.selection.focused, Some(os("report.pdf")));
    assert_eq!(tab.selection.anchor, Some(os("report.pdf")));
}

#[test]
fn nav_back_and_forward_move_between_folders_and_do_nothing_on_empty_stacks() {
    let mut workspace = workspace();
    workspace.nav_go(folder("/tmp/a"), None).unwrap();
    workspace.nav_go(folder("/tmp/b"), None).unwrap();

    workspace.nav_back().unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.folder, folder("/tmp/a"));
    assert_eq!(tab.forward, vec![folder("/tmp/b")]);

    workspace.nav_back().unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.folder, folder("/tmp/start"));
    let before = workspace.clone();
    assert_eq!(workspace.nav_back().unwrap(), Vec::new());
    assert_eq!(workspace, before);

    workspace.nav_forward().unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.folder, folder("/tmp/a"));
}

#[test]
fn history_stacks_are_capped_at_one_hundred_dropping_the_oldest() {
    let mut workspace = workspace();
    for index in 0..105 {
        workspace
            .nav_go(folder(&format!("/tmp/{index}")), None)
            .unwrap();
    }
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.back.len(), HISTORY_LIMIT);
    assert_eq!(tab.back.first(), Some(&folder("/tmp/4")));
    assert_eq!(tab.back.last(), Some(&folder("/tmp/103")));

    for _ in 0..105 {
        workspace.nav_back().unwrap();
    }
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.forward.len(), HISTORY_LIMIT);
    assert_eq!(tab.back.len(), 0);
}

#[test]
fn recent_dirs_follow_successful_navigations_newest_first_distinct_and_capped() {
    let mut workspace = workspace();
    assert!(workspace.recent_dirs.is_empty());

    for path in ["/tmp/a", "/tmp/b", "/tmp/c", "/tmp/d", "/tmp/e"] {
        workspace.nav_go(folder(path), None).unwrap();
    }
    assert_eq!(
        workspace.recent_dirs,
        ["/tmp/e", "/tmp/d", "/tmp/c", "/tmp/b", "/tmp/a"]
            .map(PathBuf::from)
            .to_vec()
    );

    workspace.nav_go(folder("/tmp/f"), None).unwrap();
    assert_eq!(
        workspace.recent_dirs,
        ["/tmp/f", "/tmp/e", "/tmp/d", "/tmp/c", "/tmp/b"]
            .map(PathBuf::from)
            .to_vec()
    );

    // A revisit moves the path to the front; it does not add a second entry.
    workspace.nav_go(folder("/tmp/d"), None).unwrap();
    assert_eq!(
        workspace.recent_dirs,
        ["/tmp/d", "/tmp/f", "/tmp/e", "/tmp/c", "/tmp/b"]
            .map(PathBuf::from)
            .to_vec()
    );

    // A relative path is never recorded, even if the model accepted it.
    workspace.nav_go(folder("relative"), None).unwrap();
    assert_eq!(
        workspace.recent_dirs,
        ["/tmp/d", "/tmp/f", "/tmp/e", "/tmp/c", "/tmp/b"]
            .map(PathBuf::from)
            .to_vec()
    );
}

#[test]
fn recent_dirs_follow_back_and_forward_but_not_focus_or_failed_navigation() {
    let mut workspace = workspace();
    workspace.nav_go(folder("/tmp/a"), None).unwrap();
    workspace.nav_go(folder("/tmp/b"), None).unwrap();
    assert_eq!(
        workspace.recent_dirs,
        [PathBuf::from("/tmp/b"), PathBuf::from("/tmp/a")]
    );

    workspace.nav_back().unwrap();
    assert_eq!(
        workspace.recent_dirs,
        [PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]
    );
    workspace.nav_forward().unwrap();
    assert_eq!(
        workspace.recent_dirs,
        [PathBuf::from("/tmp/b"), PathBuf::from("/tmp/a")]
    );

    let before = workspace.recent_dirs.clone();
    workspace.focus_window(workspace.windows[0].id).unwrap();
    assert_eq!(workspace.recent_dirs, before);
    assert!(workspace.nav_go(folder("/tmp/b"), None).unwrap().is_empty());
    assert_eq!(workspace.recent_dirs, before);

    let mut empty = Workspace::with_home(home());
    assert_eq!(
        empty.nav_go(folder("/tmp/nowhere"), None),
        Err(WorkspaceError::NoWindow)
    );
    assert!(empty.recent_dirs.is_empty());
}

#[test]
fn restore_keeps_the_stored_recent_order_and_sanitizes_the_list() {
    let data = RestoreData {
        focused_window: 0,
        recent_dirs: vec![
            folder("/tmp/b"),
            folder("/tmp/a"),
            folder("/tmp/b"),
            folder("relative"),
            folder("/tmp/c"),
            folder("/tmp/d"),
            folder("/tmp/e"),
            folder("/tmp/f"),
        ],
        windows: vec![restore_window(
            vec![restore_group(
                vec![restore_tab("/tmp/a"), restore_tab("/tmp/b")],
                [vec![0], vec![1]],
            )],
            vec![0],
        )],
    };

    let (workspace, problems) = Workspace::restore(home(), data);
    assert!(problems.is_empty(), "{problems:?}");
    workspace.check_invariants().unwrap();
    assert_eq!(
        workspace.recent_dirs,
        [
            PathBuf::from("/tmp/b"),
            PathBuf::from("/tmp/a"),
            PathBuf::from("/tmp/c"),
            PathBuf::from("/tmp/d"),
            PathBuf::from("/tmp/e"),
        ]
    );
}

#[test]
fn nav_up_stops_at_the_root() {
    let mut workspace = workspace();
    workspace.nav_go(folder("/tmp/a/b"), None).unwrap();
    workspace.nav_up().unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.folder, folder("/tmp/a"));

    workspace.nav_up().unwrap();
    workspace.nav_up().unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.folder, folder("/"));

    let before = workspace.clone();
    assert_eq!(workspace.nav_up().unwrap(), Vec::new());
    assert_eq!(workspace, before);
}

#[test]
fn rubber_band_selection_replaces_adds_and_subtracts() {
    let mut workspace = workspace();
    let selection = |workspace: &Workspace| {
        let window = workspace.focused().unwrap();
        window.tab(window.focused_tab).unwrap().selection.clone()
    };

    workspace.file_click(os("old")).unwrap();
    let events = workspace
        .selection_drag(&[os("b"), os("d")], false, false)
        .unwrap();
    assert!(matches!(
        events.as_slice(),
        [Event::SelectionChanged { .. }]
    ));
    let plain = selection(&workspace);
    assert_eq!(plain.names, BTreeSet::from([os("b"), os("d")]));
    assert_eq!(plain.focused, Some(os("b")));
    assert_eq!(plain.anchor, Some(os("b")));

    // Shift adds exactly the hits, including disjoint ones.
    workspace
        .selection_drag(&[os("a"), os("f")], false, true)
        .unwrap();
    let added = selection(&workspace);
    assert_eq!(
        added.names,
        BTreeSet::from([os("a"), os("b"), os("d"), os("f")])
    );
    assert_eq!(added.focused, Some(os("a")));
    assert_eq!(added.anchor, plain.anchor);

    // Ctrl removes selected hits and leaves unselected hits alone.
    workspace
        .selection_drag(&[os("a"), os("c")], true, false)
        .unwrap();
    let subtracted = selection(&workspace);
    assert_eq!(
        subtracted.names,
        BTreeSet::from([os("b"), os("d"), os("f")])
    );
    assert_eq!(subtracted.focused, None);
    assert_eq!(subtracted.anchor, plain.anchor);

    // Ctrl wins when both modifiers are held.
    workspace
        .selection_drag(&[os("d"), os("e")], true, true)
        .unwrap();
    let both = selection(&workspace);
    assert_eq!(both.names, BTreeSet::from([os("b"), os("f")]));

    for (ctrl, shift) in [(true, false), (false, true), (true, true)] {
        workspace.selection_drag(&[], ctrl, shift).unwrap();
        assert_eq!(selection(&workspace), both);
    }
    workspace.selection_drag(&[], false, false).unwrap();
    assert_eq!(selection(&workspace), FileSelection::default());
}

#[test]
fn rubber_band_selection_carries_non_utf8_names() {
    use std::os::unix::ffi::OsStringExt;

    let weird = OsString::from_vec(vec![b'f', b'o', 0xE9]);
    let mut workspace = workspace();

    workspace
        .selection_drag(std::slice::from_ref(&weird), false, false)
        .unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.selection.names, BTreeSet::from([weird.clone()]));
    assert_eq!(tab.selection.anchor, Some(weird.clone()));

    workspace.file_click(os("a")).unwrap();
    workspace
        .selection_drag(std::slice::from_ref(&weird), false, true)
        .unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(
        tab.selection.names,
        BTreeSet::from([os("a"), weird.clone()])
    );
    assert_eq!(tab.selection.focused, Some(weird));
}

/// The same rule as the grid's `folder::is_hidden_name`: a leading dot.
/// `fm-core` never names the UI's helper, so the operation takes a predicate.
fn starts_with_dot(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

#[test]
fn hiding_names_drops_only_the_hidden_selection_in_every_tab_of_every_window() {
    let mut workspace = Workspace::with_home(home());
    workspace.window_new(Some(folder("/tmp/one"))).unwrap();
    workspace.tab_new(Some(folder("/tmp/two"))).unwrap();
    let (window_one, tabs_one) = {
        let window = workspace.focused().unwrap();
        let ids = window
            .groups
            .values()
            .flat_map(|group| group.tabs.iter().map(|tab| tab.id))
            .collect::<Vec<_>>();
        (window.id, ids)
    };
    workspace.window_new(Some(folder("/tmp/quiet"))).unwrap();
    let window_two = workspace.focused().unwrap().id;
    let quiet_tab = workspace.focused().unwrap().focused_tab;

    workspace.focus_window(window_one).unwrap();
    workspace.focus_tab(tabs_one[0]).unwrap();
    workspace.file_click(os("visible.txt")).unwrap();
    workspace.file_ctrl_click(os(".hidden-file")).unwrap();
    workspace.file_ctrl_click(os(".git")).unwrap();

    workspace.focus_tab(tabs_one[1]).unwrap();
    workspace.file_click(os(".dotfile")).unwrap();
    workspace.file_ctrl_click(os("keep.txt")).unwrap();

    workspace.focus_window(window_two).unwrap();
    workspace.focus_tab(quiet_tab).unwrap();
    workspace.file_click(os("plain.txt")).unwrap();

    let (dropped, events) = workspace.selection_drop_hidden(starts_with_dot);
    assert_eq!(dropped, 3, "three selected names began with a dot");
    assert_eq!(
        events,
        vec![Event::SelectionChanged { window: window_one }],
        "the window with no hidden name gets no event"
    );

    workspace.focus_window(window_one).unwrap();
    let tab = workspace.focused().unwrap().tab(tabs_one[0]).unwrap();
    assert_eq!(tab.selection.names, BTreeSet::from([os("visible.txt")]));
    assert_eq!(
        tab.selection.focused, None,
        "the focused name was hidden, so it dropped too"
    );
    assert_eq!(tab.selection.anchor, Some(os("visible.txt")));

    let tab = workspace.focused().unwrap().tab(tabs_one[1]).unwrap();
    assert_eq!(tab.selection.names, BTreeSet::from([os("keep.txt")]));
    assert_eq!(tab.selection.focused, Some(os("keep.txt")));
    assert_eq!(
        tab.selection.anchor, None,
        "the anchor was hidden, so the next Shift does not range from it"
    );

    let quiet = workspace
        .windows
        .iter()
        .find(|window| window.id == window_two)
        .unwrap()
        .tab(quiet_tab)
        .unwrap();
    assert_eq!(quiet.selection.names, BTreeSet::from([os("plain.txt")]));
    assert_eq!(quiet.selection.focused, Some(os("plain.txt")));

    workspace.check_invariants().unwrap();
}

#[test]
fn hiding_names_with_a_fully_hidden_selection_leaves_a_clean_tab() {
    let mut workspace = workspace();
    workspace.file_click(os(".one")).unwrap();
    workspace.file_ctrl_click(os(".two")).unwrap();

    let (dropped, events) = workspace.selection_drop_hidden(starts_with_dot);
    assert_eq!(dropped, 2);
    let window = workspace.focused().unwrap();
    assert_eq!(events, vec![Event::SelectionChanged { window: window.id }]);
    let tab = window.tab(window.focused_tab).unwrap();
    assert_eq!(tab.selection, FileSelection::default());
    workspace.check_invariants().unwrap();
}

#[test]
fn a_drag_from_a_non_focused_split_tile_focuses_and_selects_that_tile_only() {
    let mut workspace = Workspace::with_home(home());
    workspace
        .window_new(Some(PathBuf::from("/tmp/start")))
        .unwrap();
    let (group, tabs) = split_first(&mut workspace, 2);
    let source = tabs[0];
    let sibling = tabs[1];

    workspace.focus_tab(sibling).unwrap();
    workspace.file_click(os("keep")).unwrap();
    workspace.focus_tab(source).unwrap();
    workspace.file_click(os("old")).unwrap();
    // The drag starts while the sibling owns the focus.
    workspace.focus_tab(sibling).unwrap();

    let mut events = workspace.focus_tab(source).unwrap();
    let mut selection = workspace
        .selection_drag(&[os("a"), os("b")], false, false)
        .unwrap();
    events.append(&mut selection);

    let window = workspace.focused().unwrap();
    assert_eq!(window.focused_tab, source);
    assert_eq!(
        window.groups[&group].tab(source).unwrap().selection.names,
        BTreeSet::from([os("a"), os("b")])
    );
    assert_eq!(
        window.groups[&group].tab(sibling).unwrap().selection.names,
        BTreeSet::from([os("keep")]),
        "the sibling keeps its own selection"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::FocusChanged { tab, .. } if *tab == source)),
        "{events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::SelectionChanged { .. }))
            .count(),
        1,
        "the drag is one selection update"
    );
}

#[test]
fn selection_all_uses_the_handlers_names_and_none_clears_them() {
    let mut workspace = workspace();
    let names = [os("a"), os("b"), os("c")];
    let events = workspace.selection_all(&names).unwrap();
    assert!(matches!(events[0], Event::SelectionChanged { .. }));
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.selection.names, names.iter().cloned().collect());
    assert_eq!(tab.selection.focused, None);

    workspace.selection_none().unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert!(tab.selection.names.is_empty());
    assert_eq!(tab.selection.anchor, None);
}

#[test]
fn file_clicks_follow_the_strip_rules() {
    let mut workspace = workspace();
    let order = [os("a"), os("b"), os("c"), os("d")];

    workspace.file_click(os("b")).unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.selection.names, BTreeSet::from([os("b")]));
    assert_eq!(tab.selection.focused, Some(os("b")));
    assert_eq!(tab.selection.anchor, Some(os("b")));

    workspace.file_ctrl_click(os("d")).unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.selection.names, BTreeSet::from([os("b"), os("d")]));
    assert_eq!(tab.selection.anchor, Some(os("b")));

    workspace.file_shift_click(os("c"), &order).unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.selection.names, BTreeSet::from([os("b"), os("c")]));
    assert_eq!(tab.selection.focused, Some(os("c")));
    assert_eq!(tab.selection.anchor, Some(os("b")));

    workspace.file_click(os("d")).unwrap();
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.selection.names, BTreeSet::from([os("d")]));
    assert_eq!(tab.selection.anchor, Some(os("d")));
}

#[test]
fn pill_clicks_follow_the_strip_rules() {
    let mut workspace = workspace();
    workspace.tab_new(None).unwrap();
    workspace.tab_new(None).unwrap();
    workspace.tab_new(None).unwrap();
    let window = workspace.focused().unwrap();
    let tabs: Vec<TabId> = window
        .pills
        .iter()
        .map(|group| window.groups[group].tabs[0].id)
        .collect();

    workspace.pill_click(0).unwrap();
    workspace.pill_ctrl_click(2).unwrap();
    let window = workspace.focused().unwrap();
    assert_eq!(window.selection.selected, [false, false, true, false]);
    assert_eq!(window.selection.anchor, 0);
    assert_eq!(window.focused_tab, tabs[2]);

    workspace.pill_shift_click(3).unwrap();
    let window = workspace.focused().unwrap();
    assert_eq!(window.selection.selected, [true, true, true, true]);
    assert_eq!(window.selection.anchor, 0);
    assert_eq!(window.focused_tab, tabs[3]);

    workspace.pill_click(1).unwrap();
    let window = workspace.focused().unwrap();
    assert!(window.selection.selected.iter().all(|selected| !selected));
    assert_eq!(window.selection.anchor, 1);
    assert_eq!(window.focused_tab, tabs[1]);
}

#[test]
fn the_scroll_anchor_is_recorded_and_a_repeat_is_a_no_op() {
    let mut workspace = workspace();
    let events = workspace.record_scroll_anchor(Some(os("first"))).unwrap();
    assert!(matches!(events[0], Event::ScrollAnchorChanged { .. }));
    let tab = workspace
        .focused()
        .unwrap()
        .tab(workspace.focused().unwrap().focused_tab)
        .unwrap();
    assert_eq!(tab.scroll_anchor, Some(os("first")));

    let before = workspace.clone();
    assert_eq!(
        workspace.record_scroll_anchor(Some(os("first"))).unwrap(),
        Vec::new()
    );
    assert_eq!(workspace, before);
}

#[test]
fn a_tile_drop_swaps_reorders_and_inserts() {
    let mut workspace = workspace();
    let (group_id, tabs) = split_first(&mut workspace, 4);
    let window = workspace.focused().unwrap();
    assert_eq!(
        window.groups[&group_id].layout.columns,
        [vec![tabs[0], tabs[1]], vec![tabs[2], tabs[3]]]
    );

    let events = workspace
        .apply_tile_drop(tabs[0], Drop::Swap(tabs[2]))
        .unwrap();
    assert!(matches!(events[0], Event::LayoutChanged { .. }));
    let group = &workspace.focused().unwrap().groups[&group_id];
    assert_eq!(
        group.layout.columns,
        [vec![tabs[2], tabs[1]], vec![tabs[0], tabs[3]]]
    );
    let order: Vec<TabId> = group.tabs.iter().map(|tab| tab.id).collect();
    assert_eq!(order, vec![tabs[2], tabs[1], tabs[0], tabs[3]]);

    workspace
        .apply_tile_drop(tabs[1], Drop::Insert { column: 1, row: 2 })
        .unwrap();
    let group = &workspace.focused().unwrap().groups[&group_id];
    assert_eq!(column_counts(&group.layout.columns), vec![1, 3]);
    assert_eq!(
        group.layout.columns,
        [vec![tabs[2]], vec![tabs[0], tabs[3], tabs[1]]]
    );
    assert_eq!(group.layout.heights, [Heights::Default, Heights::Default]);
}

#[test]
fn a_drop_that_would_empty_a_column_is_refused_and_changes_nothing() {
    let mut workspace = workspace();
    let (group_id, tabs) = split_first(&mut workspace, 4);
    workspace
        .apply_tile_drop(tabs[3], Drop::Insert { column: 0, row: 2 })
        .unwrap();
    assert_eq!(
        column_counts(
            &workspace.focused().unwrap().groups[&group_id]
                .layout
                .columns
        ),
        vec![3, 1]
    );

    let before = workspace.clone();
    assert_eq!(
        workspace
            .apply_tile_drop(tabs[1], Drop::Insert { column: 0, row: 1 })
            .unwrap_err(),
        WorkspaceError::DropRefused
    );
    assert_eq!(workspace, before);

    assert_eq!(
        workspace
            .apply_tile_drop(tabs[0], Drop::Swap(tabs[0]))
            .unwrap_err(),
        WorkspaceError::DropRefused
    );
    assert_eq!(
        workspace
            .apply_tile_drop(tabs[0], Drop::Insert { column: 2, row: 0 })
            .unwrap_err(),
        WorkspaceError::DropRefused
    );
}

#[test]
fn hand_heights_need_one_entry_per_tile_and_the_width_share_is_permille() {
    let mut workspace = workspace();
    let (group_id, tabs) = split_first(&mut workspace, 4);
    let window = workspace.focused().unwrap();
    assert_eq!(window.groups[&group_id].layout.columns[0].len(), 2);

    let events = workspace
        .set_column_heights(0, Heights::Hand(vec![400, 600]))
        .unwrap();
    assert!(matches!(events[0], Event::LayoutChanged { .. }));
    assert_eq!(
        workspace.focused().unwrap().groups[&group_id]
            .layout
            .heights[0],
        Heights::Hand(vec![400, 600])
    );

    let before = workspace.clone();
    assert_eq!(
        workspace
            .set_column_heights(0, Heights::Hand(vec![400]))
            .unwrap_err(),
        WorkspaceError::HeightsLength {
            expected: 2,
            got: 1
        }
    );
    assert_eq!(workspace, before);
    assert_eq!(
        workspace
            .set_column_heights(2, Heights::Default)
            .unwrap_err(),
        WorkspaceError::ColumnOutOfRange(2)
    );
    assert_eq!(
        workspace
            .set_column_widths(vec![Width::Hand(-1), Width::Default])
            .unwrap_err(),
        WorkspaceError::WidthOutOfRange(-1)
    );
    assert_eq!(
        workspace
            .set_column_widths(vec![Width::Default; 3])
            .unwrap_err(),
        WorkspaceError::WidthsLength {
            expected: 2,
            got: 3
        }
    );

    workspace
        .set_column_widths(vec![Width::Hand(750), Width::Default])
        .unwrap();
    assert_eq!(
        workspace.focused().unwrap().groups[&group_id].layout.widths,
        vec![Width::Hand(750), Width::Default]
    );
    let _ = tabs;
}

#[test]
fn the_second_launch_with_no_paths_opens_one_window_at_home() {
    let mut workspace = Workspace::with_home(home());
    let events = workspace.open_request(&[]).unwrap();
    assert!(matches!(events[0], Event::WindowOpened(_)));
    assert_eq!(workspace.windows.len(), 1);
    let window = workspace.focused().unwrap();
    assert_eq!(window.tab_count(), 1);
    assert_eq!(window.groups[&window.pills[0]].tabs[0].folder, home());
}

#[test]
fn the_second_launch_with_folders_opens_one_tab_each_in_the_focused_window() {
    let mut workspace = Workspace::with_home(home());
    let events = workspace
        .open_request(&[folder("/tmp/a"), folder("/tmp/b"), folder("/tmp/c")])
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::TabAdded { .. }))
            .count(),
        3
    );
    assert_eq!(workspace.windows.len(), 1);
    let window = workspace.focused().unwrap();
    assert_eq!(window.pills.len(), 3);
    let folders: Vec<PathBuf> = window
        .pills
        .iter()
        .map(|group| window.groups[group].tabs[0].folder.clone())
        .collect();
    assert_eq!(
        folders,
        vec![folder("/tmp/a"), folder("/tmp/b"), folder("/tmp/c")]
    );
    assert_eq!(
        window.groups[&window.pills[2]].tabs[0].id,
        window.focused_tab
    );

    // With a window already open, the tabs still land in that window.
    let window_id = window.id;
    workspace
        .open_request(&[folder("/tmp/d"), folder("/tmp/e")])
        .unwrap();
    assert_eq!(workspace.windows.len(), 1);
    let window = workspace.focused().unwrap();
    assert_eq!(window.id, window_id);
    assert_eq!(window.pills.len(), 5);
    assert_eq!(
        window.groups[&window.pills[4]].tabs[0].folder,
        folder("/tmp/e")
    );
}

#[test]
fn a_failed_operation_changes_nothing() {
    let mut workspace = workspace();
    workspace.tab_new(None).unwrap();

    let before = workspace.clone();
    assert!(workspace.tab_focus(99).is_err());
    assert_eq!(workspace, before);

    assert!(workspace.tab_move(0, 99).is_err());
    assert_eq!(workspace, before);

    assert!(workspace.group_add_tab(99).is_err());
    assert_eq!(workspace, before);

    assert!(workspace.group_rename("").is_err());
    assert_eq!(workspace, before);

    assert!(
        workspace
            .set_column_widths(vec![Width::Hand(MAX_HAND_WIDTH + 1)])
            .is_err()
    );
    assert_eq!(workspace, before);
}

fn restore_tab(folder_name: &str) -> RestoreTab {
    RestoreTab {
        folder: folder(folder_name),
        ..RestoreTab::default()
    }
}

fn restore_group(tabs: Vec<RestoreTab>, columns: impl Into<Vec<Vec<usize>>>) -> RestoreGroup {
    RestoreGroup {
        name: None,
        number: 1,
        widths: Vec::new(),
        heights: Vec::new(),
        columns: columns.into(),
        tabs,
    }
}

fn restore_window(groups: Vec<RestoreGroup>, pills: Vec<usize>) -> RestoreWindow {
    RestoreWindow {
        pills,
        groups,
        focused_tab: 0,
    }
}

#[test]
fn restore_replaces_a_column_list_that_does_not_match_its_tabs() {
    let data = RestoreData {
        focused_window: 0,
        recent_dirs: Vec::new(),
        windows: vec![restore_window(
            vec![restore_group(
                vec![restore_tab("/tmp/a"), restore_tab("/tmp/b")],
                [vec![0, 1], Vec::new()],
            )],
            vec![0],
        )],
    };

    let (workspace, problems) = Workspace::restore(home(), data);
    assert_eq!(
        problems,
        vec![RestoreProblem::Columns {
            window: 0,
            group: 0
        }]
    );
    workspace.check_invariants().unwrap();

    let window = &workspace.windows[0];
    let group = &window.groups[&window.pills[0]];
    let ids: Vec<TabId> = group.tabs.iter().map(|tab| tab.id).collect();
    assert_eq!(group.layout.columns, initial_columns(&ids));
}

#[test]
fn restore_repairs_hand_heights_of_the_wrong_length() {
    let mut group = restore_group(
        vec![
            restore_tab("/tmp/a"),
            restore_tab("/tmp/b"),
            restore_tab("/tmp/c"),
        ],
        [vec![0, 1], vec![2]],
    );
    group.heights = vec![Some(vec![420, 260]), Some(vec![300, 400])];

    let data = RestoreData {
        focused_window: 0,
        recent_dirs: Vec::new(),
        windows: vec![restore_window(vec![group], vec![0])],
    };

    let (workspace, problems) = Workspace::restore(home(), data);
    assert_eq!(
        problems,
        vec![RestoreProblem::Heights {
            window: 0,
            group: 0,
            column: 1
        }]
    );
    workspace.check_invariants().unwrap();

    let window = &workspace.windows[0];
    let group = &window.groups[&window.pills[0]];
    assert_eq!(group.layout.heights[0], Heights::Hand(vec![420, 260]));
    assert_eq!(group.layout.heights[1], Heights::Default);
}

#[test]
fn restore_repairs_a_hand_width_out_of_range() {
    let mut group = restore_group(
        vec![
            restore_tab("/tmp/a"),
            restore_tab("/tmp/b"),
            restore_tab("/tmp/c"),
        ],
        vec![vec![0], vec![1], vec![2]],
    );
    group.widths = vec![
        Width::Hand(480),
        Width::Hand(-5),
        Width::Hand(MAX_HAND_WIDTH + 1),
    ];

    let data = RestoreData {
        focused_window: 0,
        recent_dirs: Vec::new(),
        windows: vec![restore_window(vec![group], vec![0])],
    };

    let (workspace, problems) = Workspace::restore(home(), data);
    assert_eq!(
        problems,
        vec![
            RestoreProblem::Width {
                window: 0,
                group: 0,
                column: 1,
                value: -5
            },
            RestoreProblem::Width {
                window: 0,
                group: 0,
                column: 2,
                value: MAX_HAND_WIDTH + 1
            },
        ]
    );
    workspace.check_invariants().unwrap();

    let window = &workspace.windows[0];
    assert_eq!(
        window.groups[&window.pills[0]].layout.widths,
        vec![Width::Hand(480), Width::Default, Width::Default]
    );
}

#[test]
fn restore_repairs_a_focused_tab_out_of_range() {
    let mut window = restore_window(
        vec![restore_group(
            vec![restore_tab("/tmp/a"), restore_tab("/tmp/b")],
            [vec![0], vec![1]],
        )],
        vec![0],
    );
    window.focused_tab = 9;

    let data = RestoreData {
        focused_window: 0,
        recent_dirs: Vec::new(),
        windows: vec![window],
    };

    let (workspace, problems) = Workspace::restore(home(), data);
    assert_eq!(
        problems,
        vec![RestoreProblem::FocusedTab {
            window: 0,
            index: 9
        }]
    );
    workspace.check_invariants().unwrap();

    let window = &workspace.windows[0];
    let group = &window.groups[&window.pills[0]];
    assert_eq!(window.focused_tab, group.tabs[0].id);
}

#[test]
fn restore_trims_history_from_the_oldest_end() {
    let mut tab = restore_tab("/tmp/now");
    tab.back = (0..105)
        .map(|index| folder(&format!("/tmp/{index}")))
        .collect();
    tab.forward = (0..101)
        .map(|index| folder(&format!("/tmp/forward-{index}")))
        .collect();

    let data = RestoreData {
        focused_window: 0,
        recent_dirs: Vec::new(),
        windows: vec![restore_window(
            vec![restore_group(vec![tab], [vec![0], Vec::new()])],
            vec![0],
        )],
    };

    let (workspace, problems) = Workspace::restore(home(), data);
    assert_eq!(
        problems,
        vec![
            RestoreProblem::HistoryTrimmed {
                window: 0,
                group: 0,
                tab: 0,
                dropped: 5
            },
            RestoreProblem::HistoryTrimmed {
                window: 0,
                group: 0,
                tab: 0,
                dropped: 1
            }
        ]
    );
    workspace.check_invariants().unwrap();

    let window = &workspace.windows[0];
    let tab = &window.groups[&window.pills[0]].tabs[0];
    assert_eq!(tab.back.len(), HISTORY_LIMIT);
    assert_eq!(tab.back.first(), Some(&folder("/tmp/5")));
    assert_eq!(tab.forward.len(), HISTORY_LIMIT);
    assert_eq!(tab.forward.first(), Some(&folder("/tmp/forward-1")));
}

#[test]
fn restore_drops_an_empty_group_and_an_empty_window() {
    let data = RestoreData {
        focused_window: 1,
        recent_dirs: Vec::new(),
        windows: vec![
            restore_window(
                vec![
                    restore_group(vec![restore_tab("/tmp/kept")], [vec![0], Vec::new()]),
                    restore_group(Vec::new(), [Vec::new(), Vec::new()]),
                ],
                vec![0, 1],
            ),
            restore_window(
                vec![restore_group(Vec::new(), [Vec::new(), Vec::new()])],
                vec![0],
            ),
        ],
    };

    let (workspace, problems) = Workspace::restore(home(), data);
    assert_eq!(
        problems,
        vec![
            RestoreProblem::EmptyGroup {
                window: 0,
                group: 1
            },
            RestoreProblem::EmptyGroup {
                window: 1,
                group: 0
            },
            RestoreProblem::EmptyWindow { window: 1 }
        ]
    );
    workspace.check_invariants().unwrap();
    assert_eq!(workspace.windows.len(), 1);
    assert_eq!(workspace.windows[0].pills.len(), 1);
    assert_eq!(workspace.focused_window, Some(workspace.windows[0].id));
}

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            self.next_u32() as usize % n
        }
    }
}

#[test]
fn a_long_random_sequence_keeps_the_invariants() {
    let mut workspace = Workspace::with_home(home());
    workspace
        .window_new(Some(PathBuf::from("/tmp/random")))
        .unwrap();
    let mut lcg = Lcg::new(0x5eed_1234_abcd_0001);
    let folders = [folder("/tmp/a"), folder("/tmp/b"), folder("/tmp/c")];
    let names = [os("alpha"), os("beta"), os("gamma"), os("delta")];

    for step in 0..1500 {
        let window = workspace.focused().cloned();
        let pill_count = window.as_ref().map_or(0, |window| window.pills.len());
        let tabs: Vec<TabId> = window
            .as_ref()
            .map(|window| {
                window
                    .groups
                    .values()
                    .flat_map(|group| group.tabs.iter().map(|tab| tab.id))
                    .collect()
            })
            .unwrap_or_default();
        let first_group = window
            .as_ref()
            .and_then(|window| window.pills.first().copied());
        let action = lcg.below(26);

        match action {
            0 => {
                workspace
                    .window_new(Some(folders[lcg.below(folders.len())].clone()))
                    .ok();
            }
            1 => {
                workspace.window_close().ok();
            }
            2 => {
                workspace
                    .tab_new(Some(folders[lcg.below(folders.len())].clone()))
                    .ok();
            }
            3 => {
                workspace.tab_new(None).ok();
            }
            4 => {
                workspace.tab_close().ok();
            }
            5 if pill_count > 0 => {
                workspace.tab_focus(lcg.below(pill_count)).ok();
            }
            6 if pill_count > 0 => {
                workspace
                    .tab_move(lcg.below(pill_count), lcg.below(pill_count))
                    .ok();
            }
            7 if pill_count > 0 => {
                workspace.group_add_tab(lcg.below(pill_count)).ok();
            }
            8 => {
                workspace.group_close().ok();
            }
            9 => {
                workspace
                    .group_rename(if lcg.below(4) == 0 { " " } else { "Work" })
                    .ok();
            }
            10 => {
                workspace.group_split().ok();
            }
            11 => {
                workspace.tab_close_selected().ok();
            }
            12 => {
                workspace
                    .nav_go(folders[lcg.below(folders.len())].clone(), None)
                    .ok();
            }
            13 => {
                workspace
                    .nav_go(
                        folders[lcg.below(folders.len())].clone(),
                        Some(names[lcg.below(names.len())].clone()),
                    )
                    .ok();
            }
            14 => {
                workspace.nav_back().ok();
            }
            15 => {
                workspace.nav_forward().ok();
            }
            16 => {
                workspace.nav_up().ok();
            }
            17 => {
                workspace.selection_all(&names).ok();
            }
            18 => {
                workspace.selection_none().ok();
            }
            19 if pill_count > 0 => {
                workspace.pill_click(lcg.below(pill_count)).ok();
            }
            20 if pill_count > 0 => {
                workspace.pill_ctrl_click(lcg.below(pill_count)).ok();
            }
            21 if pill_count > 0 => {
                workspace.pill_shift_click(lcg.below(pill_count)).ok();
            }
            22 => {
                workspace.tab_open_in_new_window().ok();
            }
            23 if !tabs.is_empty() => {
                let from = tabs[lcg.below(tabs.len())];
                let drop = if lcg.below(2) == 0 {
                    Drop::Swap(tabs[lcg.below(tabs.len())])
                } else {
                    Drop::Insert {
                        column: lcg.below(2),
                        row: lcg.below(5),
                    }
                };
                workspace.apply_tile_drop(from, drop).ok();
            }
            24 => {
                workspace
                    .open_request(&folders[..=lcg.below(folders.len())])
                    .ok();
            }
            25 => {
                if let Some(group) = first_group {
                    let column = lcg.below(2);
                    let len = window
                        .as_ref()
                        .and_then(|window| window.groups.get(&group))
                        .and_then(|group| group.layout.columns.get(column))
                        .map(Vec::len)
                        .unwrap_or(0);
                    let heights = if lcg.below(2) == 0 {
                        Heights::Default
                    } else {
                        Heights::Hand(vec![400; if lcg.below(2) == 0 { len } else { len + 1 }])
                    };
                    workspace.set_column_heights(column, heights).ok();
                }
                let count = workspace
                    .focused()
                    .and_then(Window::focused_group)
                    .map(|group| group.layout.columns.len())
                    .unwrap_or(0);
                let widths = (0..count)
                    .map(|_| Width::Hand(lcg.below(1200) as i32))
                    .collect();
                workspace.set_column_widths(widths).ok();
            }
            _ => {}
        }

        workspace.check_invariants().unwrap_or_else(|error| {
            panic!("step {step} (action {action}) broke an invariant: {error}\n{workspace:#?}");
        });
    }

    assert!(!workspace.windows.is_empty());
}

#[test]
fn administrator_scope_follows_new_tabs_and_splits_and_leaves_in_place() {
    let mut workspace = workspace();
    let window_id = workspace.focused_window.unwrap();
    let normal = workspace.focused().unwrap().focused_tab;
    assert!(!workspace.focused().unwrap().tab(normal).unwrap().admin);

    workspace
        .tab_new_admin(folder("/etc"))
        .expect("administrator tab");
    let admin = workspace.focused().unwrap().focused_tab;
    assert!(workspace.focused().unwrap().tab(admin).unwrap().admin);

    // tab.new with a folder copies the focused tab's scope. Without a folder
    // it is an ordinary tab at home instead (P2ap).
    workspace.tab_new(Some(folder("/tmp/inherited"))).unwrap();
    let inherited = workspace.focused().unwrap().focused_tab;
    assert!(workspace.focused().unwrap().tab(inherited).unwrap().admin);
    assert_ne!(inherited, admin);

    // Leaving in place keeps the folder, history and selection.
    let tab = workspace.focused().unwrap().tab(inherited).unwrap().clone();
    let events = workspace.tab_leave_admin().unwrap();
    assert!(matches!(
        events.as_slice(),
        [Event::TabScopeChanged { window, tab: id }] if *window == window_id && *id == inherited
    ));
    let left = workspace.focused().unwrap().tab(inherited).unwrap();
    assert!(!left.admin);
    assert_eq!(left.folder, tab.folder);
    assert_eq!(left.back, tab.back);
    assert_eq!(left.selection, tab.selection);
    assert_eq!(left.scroll_anchor, tab.scroll_anchor);

    // A split keeps each tab's own scope.
    workspace.pill_ctrl_click(0).unwrap();
    workspace.pill_ctrl_click(1).unwrap();
    workspace.group_split().unwrap();
    let window = workspace.focused().unwrap();
    let flags: Vec<bool> = window
        .pills
        .iter()
        .flat_map(|id| window.groups[id].tabs.iter())
        .map(|tab| tab.admin)
        .collect();
    assert!(flags.contains(&true));
    assert!(flags.contains(&false));

    // Opening the focused administrator tab in a new window preserves it.
    let admin_tab = window
        .pills
        .iter()
        .flat_map(|id| window.groups[id].tabs.iter())
        .find(|tab| tab.admin)
        .map(|tab| tab.id)
        .unwrap();
    workspace.focus_tab(admin_tab).unwrap();
    workspace.tab_open_in_new_window().unwrap();
    let moved = workspace.focused().unwrap();
    assert!(moved.tab(moved.focused_tab).unwrap().admin);
}

#[test]
fn history_crosses_an_archive_boundary() {
    let mut workspace = workspace();
    let archive = PathBuf::from("/tmp/a.zip");
    let inside = archive.join("docs");
    workspace.nav_go(archive.clone(), None).unwrap();
    workspace.nav_go(inside.clone(), None).unwrap();
    workspace.nav_back().unwrap();
    assert_eq!(
        workspace.focused().unwrap().focused_group().unwrap().tabs[0].folder,
        archive
    );
    workspace.nav_forward().unwrap();
    assert_eq!(
        workspace.focused().unwrap().focused_group().unwrap().tabs[0].folder,
        inside
    );
}

#[test]
fn nav_up_from_an_archive_root_lands_beside_it_and_selects_it() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("gimbal-p2bd-up-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(base.join("inside")).unwrap();
    let archive = base.join("a.zip");
    std::fs::write(&archive, b"not a real archive").unwrap();
    let mut workspace = workspace();

    workspace.nav_go(archive.clone(), None).unwrap();
    workspace.nav_up().unwrap();
    let tab = workspace.focused().unwrap().focused_group().unwrap().tabs[0].clone();
    assert_eq!(tab.folder, base);
    assert_eq!(
        tab.selection.names,
        BTreeSet::from([OsString::from("a.zip")])
    );
    assert_eq!(tab.selection.focused, Some(OsString::from("a.zip")));

    // Up from a folder inside the archive does not select the child: only
    // leaving the archive's root marks the archive file.
    workspace.nav_go(archive.join("inside"), None).unwrap();
    workspace.nav_up().unwrap();
    let tab = workspace.focused().unwrap().focused_group().unwrap().tabs[0].clone();
    assert_eq!(tab.folder, archive);
    assert!(tab.selection.names.is_empty());

    let _ = std::fs::remove_dir_all(&base);
}

// P2bp: Gimbal Text's column commands on the Files model.

fn focused_layout(workspace: &Workspace) -> SplitLayout {
    workspace
        .focused()
        .unwrap()
        .focused_group()
        .unwrap()
        .layout
        .clone()
}

#[test]
fn add_column_takes_the_longest_columns_bottom_tile_and_resets_widths() {
    let mut workspace = workspace();
    split_first(&mut workspace, 5);
    let before = focused_layout(&workspace).columns;
    assert_eq!(column_counts(&before), vec![3, 2]);
    workspace
        .set_column_widths(vec![Width::Hand(500), Width::Hand(700)])
        .unwrap();
    let events = workspace.split_add_column().unwrap();
    workspace.check_invariants().unwrap();
    let layout = focused_layout(&workspace);
    assert_eq!(column_counts(&layout.columns), vec![2, 2, 1]);
    assert_eq!(layout.columns[2], vec![before[0][2]]);
    assert_eq!(layout.widths, vec![Width::Default; 3]);
    assert_eq!(workspace.focused().unwrap().focused_tab, before[0][2]);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::LayoutChanged { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::TabAdded { .. }))
    );
}

#[test]
fn add_column_with_all_singles_makes_a_new_tab_at_home() {
    let mut workspace = workspace();
    let (group_id, _) = split_first(&mut workspace, 2);
    let events = workspace.split_add_column().unwrap();
    workspace.check_invariants().unwrap();
    let window = workspace.focused().unwrap();
    let group = &window.groups[&group_id];
    assert_eq!(column_counts(&group.layout.columns), vec![1, 1, 1]);
    let new_tab = group.layout.columns[2][0];
    assert_eq!(window.focused_tab, new_tab);
    assert_eq!(window.tab(new_tab).unwrap().folder, home());
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TabAdded { tab, index: 0, .. } if *tab == new_tab
    )));
}

#[test]
fn add_column_refuses_a_single_tab() {
    let mut workspace = workspace();
    let before = workspace.clone();
    assert!(matches!(
        workspace.split_add_column(),
        Err(WorkspaceError::GroupNotSplit(_))
    ));
    assert_eq!(workspace, before);
}

#[test]
fn moving_tiles_left_right_up_and_down_follows_text_s_rules() {
    let mut workspace = workspace();
    split_first(&mut workspace, 4);
    let start = focused_layout(&workspace).columns;
    let (a, b, c, d) = (start[0][0], start[0][1], start[1][0], start[1][1]);
    // [[a, b], [c, d]]: b goes to the bottom of the next column.
    workspace.focus_tab(b).unwrap();
    workspace.split_move_tile(FocusDir::Right).unwrap();
    assert_eq!(
        focused_layout(&workspace).columns,
        vec![vec![a], vec![c, d, b]]
    );
    // At the right edge: a new column.
    workspace.split_move_tile(FocusDir::Right).unwrap();
    assert_eq!(
        focused_layout(&workspace).columns,
        vec![vec![a], vec![c, d], vec![b]]
    );
    workspace.focus_tab(d).unwrap();
    workspace.split_move_tile(FocusDir::Up).unwrap();
    assert_eq!(focused_layout(&workspace).columns[1], vec![d, c]);
    assert!(workspace.split_move_tile(FocusDir::Up).is_err());
    // A lone tile moving left from the first column has nowhere to go.
    workspace.focus_tab(a).unwrap();
    assert!(workspace.split_move_tile(FocusDir::Left).is_err());
    workspace.check_invariants().unwrap();
}

#[test]
fn focus_moves_by_direction_and_in_reading_order() {
    let mut workspace = workspace();
    split_first(&mut workspace, 5);
    let columns = focused_layout(&workspace).columns;
    // [[a, c, e], [b, d]]
    let (a, c, e) = (columns[0][0], columns[0][1], columns[0][2]);
    let (b, d) = (columns[1][0], columns[1][1]);
    let focused = |workspace: &Workspace| workspace.focused().unwrap().focused_tab;
    workspace.focus_tab(e).unwrap();
    workspace.split_focus(FocusDir::Right).unwrap();
    assert_eq!(focused(&workspace), d);
    workspace.split_focus(FocusDir::Up).unwrap();
    assert_eq!(focused(&workspace), b);
    assert!(workspace.split_focus(FocusDir::Up).is_err());
    workspace.split_focus_reading(true).unwrap();
    assert_eq!(focused(&workspace), d);
    workspace.split_focus_reading(true).unwrap();
    assert_eq!(focused(&workspace), a);
    workspace.split_focus_reading(false).unwrap();
    assert_eq!(focused(&workspace), d);
    let _ = c;
}

#[test]
fn a_new_column_drop_focuses_the_tile_and_a_close_removes_an_emptied_column() {
    let mut workspace = workspace();
    let (group_id, _) = split_first(&mut workspace, 4);
    let start = focused_layout(&workspace).columns;
    let (a, b, c, d) = (start[0][0], start[0][1], start[1][0], start[1][1]);
    workspace.focus_tab(a).unwrap();
    let events = workspace
        .apply_tile_drop(d, Drop::NewColumn { at: 1 })
        .unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::FocusChanged { tab, .. } if *tab == d))
    );
    assert_eq!(
        focused_layout(&workspace).columns,
        vec![vec![a, b], vec![d], vec![c]]
    );
    workspace.tab_close().unwrap();
    workspace.check_invariants().unwrap();
    let group = &workspace.focused().unwrap().groups[&group_id];
    assert_eq!(group.layout.columns.len(), 2);
    assert_eq!(group.layout.widths.len(), 2);
}
