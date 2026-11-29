// SPDX-License-Identifier: GPL-3.0-or-later
//! The left sidebar: pinned folders with the spike's `PinnedRowLayout`, recent
//! directories, mounted devices with drive bars, the fstab-mounted Internal
//! Drives, Remote and the main drive.
//!
//! Recent directories are one shared session list, rendered by every window.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::glib;
use gtk::subclass::prelude::*;

use fm_core::command::{Caller, Invocation};
use fm_core::config::{self, Section, SectionState};
use fm_core::volumes::{
    DeviceEntry, DeviceState, DriveAction, InternalDrive, MountStatus, RemovalStatus, VolumeId,
};
use fm_core::workspace::WindowId;

use crate::app::Process;
use crate::dnd;
use crate::look::css::bar_class;
use crate::look::motion;
use crate::look::tokens::*;
use crate::volumes::UsageValue;

const BAR_FILL_CLASSES: [&str; 11] = [
    "bar-lv0", "bar-lv1", "bar-lv2", "bar-lv3", "bar-lv4", "bar-lv5", "bar-lv6", "bar-lv7",
    "bar-lv8", "bar-lv9", "bar-full",
];
const BAR_LABEL_CLASSES: [&str; 3] = ["bar-label-lo", "bar-label-hi", "bar-label-err"];

/// Which sidebar list owns the one selection. Selecting in Pinned clears
/// Recent's selection, and the reverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarList {
    Pinned,
    Recent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarClick {
    Plain,
    Toggle,
    Range,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarMenu {
    Group,
    Single,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SidebarSelection {
    list: Option<SidebarList>,
    selected: BTreeSet<usize>,
    anchor: usize,
}

/// The sidebar's selection rules, pure: a plain click clears the selection and
/// moves the anchor; Ctrl toggles one row and also moves the anchor; Shift
/// selects the range from the anchor. A click in the other list starts a fresh
/// selection there.
fn sidebar_selection_after(
    list: SidebarList,
    state: &SidebarSelection,
    slot: usize,
    len: usize,
    click: SidebarClick,
) -> SidebarSelection {
    if slot >= len {
        return state.clone();
    }
    let mut next = if state.list == Some(list) {
        state.clone()
    } else {
        SidebarSelection {
            list: Some(list),
            selected: BTreeSet::new(),
            anchor: slot,
        }
    };
    match click {
        SidebarClick::Plain => {
            next.selected.clear();
            next.anchor = slot;
        }
        SidebarClick::Toggle => {
            if !next.selected.remove(&slot) {
                next.selected.insert(slot);
            }
            next.anchor = slot;
        }
        SidebarClick::Range => {
            let (from, to) = (next.anchor.min(slot), next.anchor.max(slot));
            next.selected.clear();
            next.selected.extend(from..=to);
        }
    }
    next
}

/// Which menu a right-click shows. A click inside a selection of two or more
/// keeps it and offers the group action; anything else makes that row the only
/// selection and offers its single-row menu.
fn sidebar_right_click(
    list: SidebarList,
    state: &SidebarSelection,
    slot: usize,
    len: usize,
) -> (SidebarSelection, SidebarMenu) {
    if slot >= len {
        return (state.clone(), SidebarMenu::Single);
    }
    let inside =
        state.list == Some(list) && state.selected.len() >= 2 && state.selected.contains(&slot);
    if inside {
        return (state.clone(), SidebarMenu::Group);
    }
    (
        SidebarSelection {
            list: Some(list),
            selected: BTreeSet::from([slot]),
            anchor: slot,
        },
        SidebarMenu::Single,
    )
}

pub struct Sidebar {
    root: gtk::Box,
    pinned: Rc<PinnedList>,
    selection: Rc<RefCell<SidebarSelection>>,
    recent_content: gtk::Box,
    devices_content: gtk::Box,
    internal_content: gtk::Box,
    /// The whole `Internal Drives` section view. It is hidden while the
    /// parsed list is empty, so a machine without such mounts sees no change.
    internal_view: gtk::Box,
    revealers: RefCell<Vec<(Section, gtk::Revealer)>>,
    devices: RefCell<Vec<(VolumeId, Rc<DriveRow>)>>,
    device_signature: RefCell<Vec<String>>,
    internal_rows: RefCell<Vec<(PathBuf, Rc<DriveRow>)>>,
    internal_signature: RefCell<Vec<String>>,
    main: Rc<DriveRow>,
    recent: RefCell<Vec<PathBuf>>,
    process: Weak<Process>,
    window: WindowId,
    home: PathBuf,
    scale: Cell<f64>,
    current: RefCell<Option<PathBuf>>,
}

impl Sidebar {
    pub fn new(process: &Rc<Process>, window: WindowId, scale: f64) -> Rc<Self> {
        let home = process.home();
        let recent = process.recent_dirs();
        let config = process.config.borrow();
        let sections = config.config().sections;
        drop(config);

        let selection = Rc::new(RefCell::new(SidebarSelection::default()));
        let pinned = PinnedList::new(process, window, home.clone(), selection.clone());
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.set_vexpand(true);

        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_vexpand(true);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&pinned.root);
        body.append(&rule());

        let recent_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        recent_content.add_css_class("gl-section-content");
        let devices_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        devices_content.add_css_class("gl-section-content");
        let internal_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        internal_content.add_css_class("gl-section-content");
        let remote_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        remote_content.add_css_class("gl-section-content");
        remote_content.append(&dir_row("No remotes"));

        let mut revealers = Vec::new();
        let mut internal_view: Option<gtk::Box> = None;
        for (name, section, content) in [
            ("Recent Directories", Section::Recent, &recent_content),
            ("Devices", Section::Devices, &devices_content),
            ("Internal Drives", Section::Internal, &internal_content),
            ("Remote", Section::Remote, &remote_content),
        ] {
            let expanded = sections.get(section) == SectionState::Expanded;
            let (view, revealer) = section_view(name, section, content, expanded, process, window);
            if section == Section::Internal {
                internal_view = Some(view.clone());
            }
            revealers.push((section, revealer));
            body.append(&view);
        }
        let internal_view = internal_view.expect("the loop built the Internal Drives section");

        scroll.set_child(Some(&body));
        root.append(&scroll);
        root.append(&rule());
        let main = DriveRow::new("Main Drive", true, scale);
        attach_click(
            &main.root,
            &Rc::downgrade(process),
            window,
            PathBuf::from("/"),
            Process::nav_go_path,
        );
        if !process.is_portal() {
            dnd::attach_folder_target(
                &main.root,
                Rc::downgrade(process),
                window,
                Rc::new(|| Some(PathBuf::from("/"))),
                None,
                None,
            );
        }
        root.append(&main.root);

        let this = Rc::new(Self {
            root,
            pinned,
            selection,
            recent_content,
            devices_content,
            internal_content,
            internal_view,
            revealers: RefCell::new(revealers),
            devices: RefCell::new(Vec::new()),
            device_signature: RefCell::new(Vec::new()),
            internal_rows: RefCell::new(Vec::new()),
            internal_signature: RefCell::new(Vec::new()),
            main,
            recent: RefCell::new(recent),
            process: Rc::downgrade(process),
            window,
            home,
            scale: Cell::new(scale),
            current: RefCell::new(None),
        });

        this.recent_content.set_focusable(true);
        let weak = Rc::downgrade(&this);
        let recent_click = gtk::GestureClick::new();
        recent_click.set_button(1);
        recent_click.connect_released(move |gesture, _, _, y| {
            if let Some(sidebar) = weak.upgrade() {
                sidebar.recent_clicked(gesture.current_event_state(), y);
            }
        });
        this.recent_content.add_controller(recent_click);

        let weak = Rc::downgrade(&this);
        let recent_right = gtk::GestureClick::new();
        recent_right.set_button(3);
        recent_right.connect_pressed(move |_, _, x, y| {
            if let Some(sidebar) = weak.upgrade() {
                sidebar.recent_context_menu(x, y);
            }
        });
        this.recent_content.add_controller(recent_right);

        let weak = Rc::downgrade(&this);
        let key = gtk::EventControllerKey::new();
        key.connect_key_pressed(move |_, key, _, _| {
            // Escape is the sidebar's only when it clears a selection; the
            // window's own Escape (search, pill selection, split drag) runs
            // otherwise.
            let cleared = key == gtk::gdk::Key::Escape
                && weak
                    .upgrade()
                    .is_some_and(|sidebar| sidebar.clear_selection());
            if cleared {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        this.root.add_controller(key);

        // Every sidebar follows the one process-shared inventory. The weak
        // upgrade returns false once this window is gone, so the volume service
        // never keeps a closed window alive.
        let weak = Rc::downgrade(&this);
        process.volumes().listen(Rc::new(move || {
            if let Some(sidebar) = weak.upgrade() {
                sidebar.refresh_from_volumes();
                true
            } else {
                false
            }
        }));

        this.reload_from_config();
        this.rebuild_recent();
        process.volumes().request_main_usage();
        this.refresh_from_volumes();
        this
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Follow a pin or section change made in the config.
    pub fn reload_from_config(&self) {
        let Some(process) = self.process.upgrade() else {
            return;
        };
        let (pins, sections) = {
            let config = process.config.borrow();
            let config = config.config();
            (config.pins.clone(), config.sections)
        };
        self.pinned.rebuild(&pins);
        self.paint_recent_selection();
        for (section, revealer) in self.revealers.borrow().iter() {
            revealer.set_reveal_child(sections.get(*section) == SectionState::Expanded);
        }
        let current = self.current.borrow().clone();
        if let Some(current) = current {
            self.set_current_folder(Some(&current));
        } else {
            self.pinned.select(None);
        }
    }

    pub fn set_current_folder(&self, folder: Option<&Path>) {
        *self.current.borrow_mut() = folder.map(Path::to_path_buf);
        match folder {
            Some(folder) => self.pinned.select_for(folder, &self.home),
            None => self.pinned.select(None),
        }
    }

    /// Show the shared Recent Directories list. It is already ordered and
    /// filtered by the workspace; rendering performs no availability probes.
    pub fn set_recent(&self, recent: &[PathBuf]) {
        {
            let mut current = self.recent.borrow_mut();
            if current.as_slice() == recent {
                return;
            }
            current.clear();
            current.extend_from_slice(recent);
        }
        self.rebuild_recent();
    }

    #[cfg(test)]
    pub(crate) fn recent_rows_for_tests(&self) -> Vec<(String, Option<String>)> {
        let mut rows = Vec::new();
        let mut child = self.recent_content.first_child();
        while let Some(row) = child {
            let label = row
                .first_child()
                .and_then(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
                .unwrap_or_default();
            rows.push((label, row.tooltip_text().map(|text| text.to_string())));
            child = row.next_sibling();
        }
        rows
    }

    pub fn set_section(&self, section: Section, state: SectionState) {
        for (candidate, revealer) in self.revealers.borrow().iter() {
            if *candidate == section {
                revealer.set_reveal_child(state == SectionState::Expanded);
                return;
            }
        }
    }

    pub fn set_scale(&self, scale: f64) {
        self.scale.set(scale);
        self.pinned.set_scale(scale);
        self.main.set_scale(scale);
        for (_, row) in self.devices.borrow().iter() {
            row.set_scale(scale);
        }
        for (_, row) in self.internal_rows.borrow().iter() {
            row.set_scale(scale);
        }
    }

    fn rebuild_recent(&self) {
        *self.selection.borrow_mut() = SidebarSelection::default();
        clear_children(&self.recent_content);
        let recent = self.recent.borrow().clone();
        for folder in recent {
            let row = dir_row(&recent_label(&folder, &self.home));
            row.set_tooltip_text(Some(&folder.display().to_string()));
            self.recent_content.append(&row);
        }
        self.paint_selection();
    }

    /// Clear the selection; `true` when there was one to clear.
    fn clear_selection(&self) -> bool {
        let had = !self.selection.borrow().selected.is_empty();
        *self.selection.borrow_mut() = SidebarSelection::default();
        self.paint_selection();
        had
    }

    fn paint_selection(&self) {
        self.pinned.paint_selection();
        self.paint_recent_selection();
    }

    fn paint_recent_selection(&self) {
        let selection = self.selection.borrow();
        let active = selection.list == Some(SidebarList::Recent) && !selection.selected.is_empty();
        let mut child = self.recent_content.first_child();
        let mut index = 0;
        while let Some(row) = child {
            row.remove_css_class("sel");
            if active && selection.selected.contains(&index) {
                row.add_css_class("sel");
            }
            index += 1;
            child = row.next_sibling();
        }
    }

    fn recent_slot(&self, y: f64) -> Option<usize> {
        let mut child = self.recent_content.first_child();
        let mut index = 0;
        while let Some(row) = child {
            if let Some(bounds) = row.compute_bounds(&self.recent_content) {
                let top = f64::from(bounds.y());
                let bottom = top + f64::from(bounds.height());
                if y >= top && y < bottom {
                    return Some(index);
                }
            }
            index += 1;
            child = row.next_sibling();
        }
        None
    }

    fn recent_clicked(&self, state: gtk::gdk::ModifierType, y: f64) {
        let Some(slot) = self.recent_slot(y) else {
            return;
        };
        let click = if state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
            SidebarClick::Toggle
        } else if state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
            SidebarClick::Range
        } else {
            SidebarClick::Plain
        };
        let next = {
            let current = self.selection.borrow();
            sidebar_selection_after(
                SidebarList::Recent,
                &current,
                slot,
                self.recent.borrow().len(),
                click,
            )
        };
        *self.selection.borrow_mut() = next;
        self.paint_selection();
        if click != SidebarClick::Plain {
            // Only a selecting click takes focus, so Escape can clear it; a
            // plain click navigates and leaves the grid's keyboard focus alone.
            self.recent_content.grab_focus();
            return;
        }
        let path = self.recent.borrow().get(slot).cloned();
        if let (Some(process), Some(path)) = (self.process.upgrade(), path) {
            process.open_recent_folder(self.window, path);
        }
    }

    fn recent_context_menu(&self, x: f64, y: f64) {
        if self
            .process
            .upgrade()
            .is_none_or(|process| process.is_portal())
        {
            return;
        }
        let Some(slot) = self.recent_slot(y) else {
            return;
        };
        let (next, menu) = {
            let current = self.selection.borrow();
            sidebar_right_click(
                SidebarList::Recent,
                &current,
                slot,
                self.recent.borrow().len(),
            )
        };
        *self.selection.borrow_mut() = next;
        self.paint_selection();

        let popover = gtk::Popover::new();
        popover.add_css_class("gl-menu");
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        match menu {
            SidebarMenu::Group => {
                let paths: Vec<PathBuf> = {
                    let selection = self.selection.borrow();
                    let recent = self.recent.borrow();
                    selection
                        .selected
                        .iter()
                        .filter_map(|index| recent.get(*index).cloned())
                        .collect()
                };
                let button = menu_action(
                    "Open in New Group",
                    "Open the selected recent folders in a new group",
                );
                let popover_for_button = popover.clone();
                let process = self.process.clone();
                let window = self.window;
                button.connect_clicked(move |_| {
                    popover_for_button.popdown();
                    let Some(arguments) = group_arguments(&paths) else {
                        return;
                    };
                    if let Some(process) = process.upgrade() {
                        process.dispatch_for_window(
                            window,
                            Caller::Ui,
                            Invocation::new("group.open", arguments),
                        );
                    }
                });
                content.append(&button);
            }
            SidebarMenu::Single => {
                let Some(path) = self.recent.borrow().get(slot).cloned() else {
                    return;
                };
                let button = menu_action(
                    "Open in New Tab",
                    &format!("Open {} in a new tab", path.display()),
                );
                let popover_for_button = popover.clone();
                let process = self.process.clone();
                let window = self.window;
                button.connect_clicked(move |_| {
                    popover_for_button.popdown();
                    let Some(arguments) = single_path_argument(&path) else {
                        return;
                    };
                    if let Some(process) = process.upgrade() {
                        process.dispatch_for_window(
                            window,
                            Caller::Ui,
                            Invocation::new("tab.new", arguments),
                        );
                    }
                });
                content.append(&button);
            }
        }
        popover.set_child(Some(&content));
        popover.set_parent(&self.recent_content);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());
        crate::popup::show(&popover);
    }

    fn refresh_from_volumes(&self) {
        self.refresh_main();
        self.sync_devices();
        self.sync_internal();
    }

    fn sync_devices(&self) {
        let Some(process) = self.process.upgrade() else {
            return;
        };
        let volumes = process.volumes();
        let entries = volumes.entries();
        let signature: Vec<String> = entries
            .iter()
            .map(|entry| match entry.state() {
                DeviceState::Mounted { root, .. } => {
                    format!(
                        "{}#{}:mounted:{}:{}:{}:{}",
                        entry.id(),
                        entry.incarnation(),
                        root.display(),
                        entry.mount_object().unwrap_or_default(),
                        entry.can_unmount(),
                        entry.can_eject()
                    )
                }
                DeviceState::Unmounted { .. } => {
                    format!("{}#{}:unmounted", entry.id(), entry.incarnation())
                }
            })
            .collect();

        if signature != *self.device_signature.borrow() {
            clear_children(&self.devices_content);
            let mut rows = Vec::with_capacity(entries.len());
            for entry in &entries {
                let row = self.build_device_row(&process, entry);
                self.devices_content.append(&row.root);
                rows.push((entry.id().clone(), row));
            }
            *self.devices.borrow_mut() = rows;
            *self.device_signature.borrow_mut() = signature;
        }

        // Usage and mount status change without changing the row identity.
        // Update text and bars in place, so focus and an open context menu
        // survive an unrelated capacity result.
        let rows = self.devices.borrow().clone();
        for (id, row) in rows {
            if let Some(entry) = entries.iter().find(|entry| entry.id() == &id) {
                self.apply_device_row(&volumes, entry, &row);
            }
        }
    }

    fn build_device_row(&self, process: &Rc<Process>, entry: &DeviceEntry) -> Rc<DriveRow> {
        let row = DriveRow::new(entry.label(), false, self.scale.get());
        row.install_cancel(Rc::downgrade(process));
        match entry.state() {
            DeviceState::Mounted { root, .. } => {
                attach_click(
                    &row.root,
                    &self.process,
                    self.window,
                    root.clone(),
                    Process::nav_go_path,
                );
                if !process.is_portal() {
                    let target = root.clone();
                    dnd::attach_folder_target(
                        &row.root,
                        self.process.clone(),
                        self.window,
                        Rc::new(move || Some(target.clone())),
                        None,
                        None,
                    );
                }
                attach_mounted_menu(
                    &row,
                    Rc::downgrade(process),
                    self.window,
                    entry.id().clone(),
                    entry.label().to_string(),
                    root.clone(),
                );
            }
            DeviceState::Unmounted { .. } => {
                attach_unmounted_click(
                    &row,
                    Rc::downgrade(process),
                    self.window,
                    entry.id().clone(),
                );
                attach_device_menu(
                    &row,
                    Rc::downgrade(process),
                    self.window,
                    entry.id().clone(),
                    entry.label().to_string(),
                );
            }
        }
        row
    }

    fn apply_device_row(
        &self,
        volumes: &crate::volumes::Volumes,
        entry: &DeviceEntry,
        row: &Rc<DriveRow>,
    ) {
        row.set_name(entry.label());
        match entry.state() {
            DeviceState::Mounted { .. } => {
                if let Some(RemovalStatus::Pending(action)) = volumes.removal_status_for(entry.id())
                {
                    let text = if volumes.cancel_requested(entry.id()) {
                        "Cancelling…"
                    } else {
                        action.pending_text()
                    };
                    let cancel_id =
                        (!volumes.cancel_requested(entry.id())).then(|| entry.id().clone());
                    let verb = match action {
                        DriveAction::Unmount => "unmounting",
                        DriveAction::Eject => "ejecting",
                    };
                    row.set_pending(text, entry.label(), cancel_id, verb);
                } else {
                    self.apply_usage(row, &volumes.usage_for_entry(entry));
                }
            }
            DeviceState::Unmounted { .. } => {
                let status = volumes.status_for(entry.id());
                match status {
                    Some(MountStatus::Pending) => {
                        let text = if volumes.cancel_requested(entry.id()) {
                            "Cancelling…"
                        } else {
                            "Mounting…"
                        };
                        let cancel_id =
                            (!volumes.cancel_requested(entry.id())).then(|| entry.id().clone());
                        row.set_pending(text, entry.label(), cancel_id, "mounting");
                    }
                    Some(status) => {
                        row.set_note(
                            &format!("Not mounted · {}", status.short()),
                            status.detail(),
                        );
                    }
                    None => {
                        row.set_note("Not mounted", entry.state().explanation());
                    }
                }
            }
        }
    }

    fn apply_usage(&self, row: &Rc<DriveRow>, usage: &UsageValue) {
        if let Some((total, free)) = usage.ready() {
            row.set_values(total, free);
        } else {
            row.set_note(usage.short(), usage.detail());
        }
    }

    fn refresh_main(&self) {
        let Some(process) = self.process.upgrade() else {
            return;
        };
        let volumes = process.volumes();
        self.main.set_name(&volumes.main_label());
        self.apply_usage(&self.main, &volumes.main_usage());
    }

    /// The Internal Drives section follows the list the volume service
    /// rebuilds from `/proc/self/mountinfo` on every monitor change and on
    /// its slow timer. Rows are rebuilt only when that list changes — the
    /// same signature approach as `sync_devices` — and the whole section is
    /// hidden while the list is empty.
    fn sync_internal(&self) {
        let Some(process) = self.process.upgrade() else {
            return;
        };
        let volumes = process.volumes();
        let drives = volumes.internal_drives();
        let signature: Vec<String> = drives
            .iter()
            .map(|drive| {
                format!(
                    "{}:{}:{}",
                    drive.device,
                    drive.mount_path.display(),
                    drive.name()
                )
            })
            .collect();

        if signature != *self.internal_signature.borrow() {
            clear_children(&self.internal_content);
            let mut rows = Vec::with_capacity(drives.len());
            for drive in &drives {
                let row = self.build_internal_row(&process, drive);
                self.internal_content.append(&row.root);
                rows.push((drive.mount_path.clone(), row));
            }
            *self.internal_rows.borrow_mut() = rows;
            *self.internal_signature.borrow_mut() = signature;
        }
        self.internal_view.set_visible(!drives.is_empty());

        // Capacity arrives after the row; update the bars in place, as with
        // Devices, so focus and an open menu survive an unrelated result.
        let rows = self.internal_rows.borrow().clone();
        for (mount_path, row) in rows {
            row.set_name(&drive_name(&drives, &mount_path));
            self.apply_usage(&row, &volumes.internal_usage(&mount_path));
        }
    }

    /// One Internal Drives row, built like a mounted Devices row: name, bar,
    /// click to open, drop target and the mounted menu — without Unmount or
    /// Eject, because an fstab mount needs root to unmount and Gimbal never
    /// offers that.
    fn build_internal_row(&self, process: &Rc<Process>, drive: &InternalDrive) -> Rc<DriveRow> {
        let row = DriveRow::new(&drive.name(), false, self.scale.get());
        row.root.set_tooltip_text(Some(&drive.tooltip()));
        attach_click(
            &row.root,
            &self.process,
            self.window,
            drive.mount_path.clone(),
            Process::nav_go_path,
        );
        if !process.is_portal() {
            let target = drive.mount_path.clone();
            dnd::attach_folder_target(
                &row.root,
                self.process.clone(),
                self.window,
                Rc::new(move || Some(target.clone())),
                None,
                None,
            );
        }
        attach_internal_menu(
            &row,
            Rc::downgrade(process),
            self.window,
            drive.name(),
            drive.mount_path.clone(),
        );
        row
    }

    #[cfg(test)]
    pub(crate) fn device_ids_for_tests(&self) -> Vec<String> {
        self.devices
            .borrow()
            .iter()
            .map(|(id, _)| id.as_str().to_string())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn device_snapshot_for_tests(
        &self,
        id: &str,
    ) -> Option<(String, String, bool, bool)> {
        let devices = self.devices.borrow();
        let (_, row) = devices
            .iter()
            .find(|(candidate, _)| candidate.as_str() == id)?;
        Some((
            row.name.text().to_string(),
            row.status.text().to_string(),
            row.bar.get_visible(),
            row.cancel.get_visible(),
        ))
    }

    #[cfg(test)]
    pub(crate) fn main_snapshot_for_tests(&self) -> (String, String, bool) {
        (
            self.main.name.text().to_string(),
            self.main.status.text().to_string(),
            self.main.bar.get_visible(),
        )
    }

    /// (name, tooltip, usage-bar-visible) for every Internal Drives row.
    #[cfg(test)]
    pub(crate) fn internal_rows_for_tests(&self) -> Vec<(String, String, bool)> {
        self.internal_rows
            .borrow()
            .iter()
            .map(|(_, row)| {
                (
                    row.name.text().to_string(),
                    row.root
                        .tooltip_text()
                        .map(|text| text.to_string())
                        .unwrap_or_default(),
                    row.bar.get_visible(),
                )
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn internal_section_visible_for_tests(&self) -> bool {
        self.internal_view.get_visible()
    }

    /// (pill title, section visible) in sidebar order, for the layout check.
    /// A pre-order walk, because the scrolled window wraps the body in a
    /// viewport the caller should not have to know about.
    #[cfg(test)]
    pub(crate) fn section_order_for_tests(&self) -> Vec<(String, bool)> {
        fn walk(widget: &gtk::Widget, found: &mut Vec<(String, bool)>) {
            if widget.has_css_class("gl-section") {
                let title = widget
                    .first_child()
                    .and_then(|pill| pill.downcast::<gtk::Button>().ok())
                    .and_then(|pill| pill.child())
                    .and_then(|label| label.downcast::<gtk::Label>().ok())
                    .map(|label| label.text().to_string())
                    .unwrap_or_default();
                found.push((title, widget.get_visible()));
                return;
            }
            let mut child = widget.first_child();
            while let Some(section) = child {
                walk(&section, found);
                child = section.next_sibling();
            }
        }
        let mut found = Vec::new();
        walk(self.root.upcast_ref(), &mut found);
        found
    }

    #[cfg(test)]
    pub(crate) fn build_internal_menu_for_tests(&self, index: usize) -> Option<Vec<gtk::Button>> {
        let process = self.process.upgrade()?;
        let drive = process.volumes().internal_drives().into_iter().nth(index)?;
        Some(
            build_internal_drive_menu(&self.process, self.window, &drive.name(), &drive.mount_path)
                .1,
        )
    }

    #[cfg(test)]
    pub(crate) fn build_mount_menu_for_tests(
        &self,
        id: &str,
    ) -> Option<(gtk::Popover, Option<gtk::Button>)> {
        let process = self.process.upgrade()?;
        let entry = process.volumes().entry(id)?;
        Some(build_device_menu(
            &self.process,
            self.window,
            entry.id(),
            entry.label(),
        ))
    }

    #[cfg(test)]
    pub(crate) fn build_mounted_menu_for_tests(
        &self,
        id: &str,
    ) -> Option<(gtk::Popover, Vec<gtk::Button>)> {
        let process = self.process.upgrade()?;
        let entry = process.volumes().entry(id)?;
        let root = entry.state().root()?.to_path_buf();
        Some(build_mounted_device_menu(
            &self.process,
            self.window,
            entry.id(),
            entry.label(),
            &root,
        ))
    }

    #[cfg(test)]
    pub(crate) fn cancel_button_for_tests(&self, id: &str) -> Option<gtk::Button> {
        let devices = self.devices.borrow();
        let (_, row) = devices
            .iter()
            .find(|(candidate, _)| candidate.as_str() == id)?;
        Some(row.cancel.clone())
    }
}

// -------------------------------------------------------------------------
// Sections, rows and drive bars
// -------------------------------------------------------------------------

fn section_view(
    name: &str,
    section: Section,
    content: &gtk::Box,
    expanded: bool,
    process: &Rc<Process>,
    window: WindowId,
) -> (gtk::Box, gtk::Revealer) {
    // A picker collapses a section for this dialog only; the setting is never
    // written back to config.toml.
    let read_only = process.is_portal();
    let view = gtk::Box::new(gtk::Orientation::Vertical, 0);
    view.add_css_class("gl-section");
    let pill = gtk::Button::new();
    pill.add_css_class("gl-section-pill");
    let label = gtk::Label::new(Some(name));
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    pill.set_child(Some(&label));
    let revealer = gtk::Revealer::new();
    revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
    revealer.set_transition_duration(motion::ms(200));
    revealer.set_reveal_child(expanded);
    revealer.set_child(Some(content));
    view.append(&pill);
    view.append(&revealer);
    let weak = Rc::downgrade(process);
    let local = revealer.clone();
    pill.connect_clicked(move |_| {
        if read_only {
            local.set_reveal_child(!local.reveals_child());
            return;
        }
        if let Some(process) = weak.upgrade() {
            process.dispatch_for_window(
                window,
                Caller::Ui,
                Invocation::new(
                    "view.toggle-section",
                    vec![("section".to_string(), section.as_str().to_string())],
                ),
            );
        }
    });
    (view, revealer)
}

fn rule() -> gtk::Box {
    let rule = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    rule.add_css_class("gl-rule");
    rule
}

fn dir_row(text: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 0);
    row.add_css_class("gl-dir-row");
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.5);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    row.append(&label);
    row
}

fn attach_click(
    widget: &impl IsA<gtk::Widget>,
    process: &Weak<Process>,
    window: WindowId,
    folder: PathBuf,
    open: fn(&Rc<Process>, WindowId, PathBuf),
) {
    let click = gtk::GestureClick::new();
    click.set_button(1);
    let weak = process.clone();
    click.connect_released(move |_, _, _, _| {
        if let Some(process) = weak.upgrade() {
            open(&process, window, folder.clone());
        }
    });
    widget.add_controller(click);
}

/// An unmounted row never navigates or accepts a drop. A primary click only
/// explains the right-click action (or why this volume cannot be mounted).
fn attach_unmounted_click(
    row: &Rc<DriveRow>,
    process: Weak<Process>,
    window: WindowId,
    id: VolumeId,
) {
    let click = gtk::GestureClick::new();
    click.set_button(1);
    let weak_row = Rc::downgrade(row);
    click.connect_released(move |_, presses, _, _| {
        let (Some(row), Some(process)) = (weak_row.upgrade(), process.upgrade()) else {
            return;
        };
        let volumes = process.volumes();
        if volumes.is_pending(&id) {
            return;
        }
        match volumes.mount_target(id.as_str()) {
            Ok(_) if presses == 2 => {
                process.dispatch_for_window(window, Caller::Ui, mount_invocation(id.as_str()));
            }
            Ok(_) if presses == 1 => row.set_note("Double-click or right-click to mount", None),
            Err(reason) => row.set_note("Not mounted", Some(&reason.to_string())),
            _ => {}
        }
    });
    row.root.add_controller(click);
}

fn attach_device_menu(
    row: &Rc<DriveRow>,
    process: Weak<Process>,
    window: WindowId,
    id: VolumeId,
    name: String,
) {
    // Mount / unmount / eject stay in the main window; a picker's sidebar
    // only navigates.
    if process.upgrade().is_none_or(|process| process.is_portal()) {
        return;
    }
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    let weak_row = Rc::downgrade(row);
    gesture.connect_pressed(move |_, _, x, y| {
        let Some(row) = weak_row.upgrade() else {
            return;
        };
        let (popover, _) = build_device_menu(&process, window, &id, &name);
        popover.set_parent(&row.root);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());
        crate::popup::show(&popover);
    });
    row.root.add_controller(gesture);
}

/// The context menu for one unmounted device. Mount is present only when the
/// shared inventory says this exact id is eligible and no request is pending.
/// The button carries that id into the one registry command.
fn build_device_menu(
    process: &Weak<Process>,
    window: WindowId,
    id: &VolumeId,
    name: &str,
) -> (gtk::Popover, Option<gtk::Button>) {
    let popover = gtk::Popover::new();
    popover.add_css_class("gl-menu");
    let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);

    let Some(process) = process.upgrade() else {
        menu.append(&menu_note("Gimbal is closing."));
        popover.set_child(Some(&menu));
        return (popover, None);
    };
    let volumes = process.volumes();
    if volumes.is_pending(id) {
        menu.append(&menu_note("Mounting…"));
        popover.set_child(Some(&menu));
        return (popover, None);
    }
    if volumes.mount_target(id.as_str()).is_err() {
        let explanation = volumes
            .entry(id.as_str())
            .and_then(|entry| entry.state().explanation().map(str::to_string))
            .unwrap_or_else(|| "This volume cannot be mounted.".to_string());
        menu.append(&menu_note(&explanation));
        popover.set_child(Some(&menu));
        return (popover, None);
    }

    let button = gtk::Button::new();
    button.add_css_class("gl-menu-item");
    button.set_child(Some(&gtk::Label::new(Some("Mount"))));
    button.update_property(&[gtk::accessible::Property::Label(&format!("Mount {name}"))]);
    let popover_for_button = popover.clone();
    let weak = Rc::downgrade(&process);
    let id = id.clone();
    button.connect_clicked(move |_| {
        popover_for_button.popdown();
        if let Some(process) = weak.upgrade() {
            process.dispatch_for_window(window, Caller::Ui, mount_invocation(id.as_str()));
        }
    });
    menu.append(&button);
    popover.set_child(Some(&menu));
    (popover, Some(button))
}

fn attach_mounted_menu(
    row: &Rc<DriveRow>,
    process: Weak<Process>,
    window: WindowId,
    id: VolumeId,
    name: String,
    root: PathBuf,
) {
    // Mount / unmount / eject stay in the main window; a picker's sidebar
    // only navigates.
    if process.upgrade().is_none_or(|process| process.is_portal()) {
        return;
    }
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    let weak_row = Rc::downgrade(row);
    gesture.connect_pressed(move |_, _, x, y| {
        let Some(row) = weak_row.upgrade() else {
            return;
        };
        let (popover, _) = build_mounted_device_menu(&process, window, &id, &name, &root);
        popover.set_parent(&row.root);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());
        crate::popup::show(&popover);
    });
    row.root.add_controller(gesture);
}

/// The context menu for one mounted device. The drive's own `can_unmount` and
/// `can_eject` answers decide; the main drive and root are never such a row.
/// While an operation runs the menu carries Cancel instead of a second action.
fn build_mounted_device_menu(
    process: &Weak<Process>,
    window: WindowId,
    id: &VolumeId,
    name: &str,
    root: &Path,
) -> (gtk::Popover, Vec<gtk::Button>) {
    let popover = gtk::Popover::new();
    popover.add_css_class("gl-menu");
    let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let mut buttons = Vec::new();

    let Some(process) = process.upgrade() else {
        menu.append(&menu_note("Gimbal is closing."));
        popover.set_child(Some(&menu));
        return (popover, buttons);
    };
    let volumes = process.volumes();

    if let Some(RemovalStatus::Pending(action)) = volumes.removal_status_for(id) {
        menu.append(&menu_note(if volumes.cancel_requested(id) {
            "Cancelling…"
        } else {
            action.pending_text()
        }));
        if !volumes.cancel_requested(id) {
            let cancel = menu_action("Cancel", &format!("Cancel {} {name}", action.verb()));
            let popover_for_button = popover.clone();
            let volume_id = id.clone();
            let weak = Rc::downgrade(&process);
            cancel.connect_clicked(move |_| {
                popover_for_button.popdown();
                if let Some(process) = weak.upgrade() {
                    process.volumes().cancel(&volume_id);
                }
            });
            menu.append(&cancel);
            buttons.push(cancel);
        }
        popover.set_child(Some(&menu));
        return (popover, buttons);
    }

    // Keep the existing row actions in place ahead of the new drive actions.
    append_open_actions(&menu, &popover, &process, window, name, root, &mut buttons);

    let Some(entry) = volumes.entry(id.as_str()) else {
        menu.append(&menu_note("That volume is no longer present."));
        popover.set_child(Some(&menu));
        return (popover, buttons);
    };
    let mut offered = 0;
    for action in [DriveAction::Unmount, DriveAction::Eject] {
        let supported = match action {
            DriveAction::Unmount => entry.can_unmount(),
            DriveAction::Eject => entry.can_eject(),
        };
        if !supported {
            continue;
        }
        let button = menu_action(action.verb(), &format!("{} {name}", action.verb()));
        let popover_for_button = popover.clone();
        let weak = Rc::downgrade(&process);
        let volume_id = id.clone();
        button.connect_clicked(move |_| {
            popover_for_button.popdown();
            if let Some(process) = weak.upgrade() {
                process.dispatch_for_window(
                    window,
                    Caller::Ui,
                    removal_invocation(action, volume_id.as_str()),
                );
            }
        });
        menu.append(&button);
        buttons.push(button);
        offered += 1;
    }
    if offered == 0 {
        menu.append(&menu_note(
            "This desktop does not offer to unmount or eject this drive.",
        ));
    }
    popover.set_child(Some(&menu));
    (popover, buttons)
}

/// The two actions every mounted row offers, shared so a Devices row and an
/// Internal Drives row cannot drift apart.
fn append_open_actions(
    menu: &gtk::Box,
    popover: &gtk::Popover,
    process: &Rc<Process>,
    window: WindowId,
    name: &str,
    root: &Path,
    buttons: &mut Vec<gtk::Button>,
) {
    let open = menu_action("Open", &format!("Open {name}"));
    {
        let popover_for_button = popover.clone();
        let weak = Rc::downgrade(process);
        let folder = root.to_path_buf();
        open.connect_clicked(move |_| {
            popover_for_button.popdown();
            if let Some(process) = weak.upgrade() {
                process.dispatch_for_window(
                    window,
                    Caller::Ui,
                    Invocation::new(
                        "nav.go",
                        vec![("path".to_string(), folder.display().to_string())],
                    ),
                );
            }
        });
    }
    menu.append(&open);
    buttons.push(open);

    let new_tab = menu_action("Open in new tab", &format!("Open {name} in a new tab"));
    {
        let popover_for_button = popover.clone();
        let weak = Rc::downgrade(process);
        let folder = root.to_path_buf();
        new_tab.connect_clicked(move |_| {
            popover_for_button.popdown();
            if let Some(process) = weak.upgrade() {
                process.dispatch_for_window(
                    window,
                    Caller::Ui,
                    Invocation::new(
                        "tab.new",
                        vec![("path".to_string(), folder.display().to_string())],
                    ),
                );
            }
        });
    }
    menu.append(&new_tab);
    buttons.push(new_tab);
}

/// An Internal Drives row's right-click gesture.
fn attach_internal_menu(
    row: &Rc<DriveRow>,
    process: Weak<Process>,
    window: WindowId,
    name: String,
    root: PathBuf,
) {
    // Mount / unmount / eject stay in the main window; a picker's sidebar
    // only navigates.
    if process.upgrade().is_none_or(|process| process.is_portal()) {
        return;
    }
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    let weak_row = Rc::downgrade(row);
    gesture.connect_pressed(move |_, _, x, y| {
        let Some(row) = weak_row.upgrade() else {
            return;
        };
        let (popover, _) = build_internal_drive_menu(&process, window, &name, &root);
        popover.set_parent(&row.root);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());
        crate::popup::show(&popover);
    });
    row.root.add_controller(gesture);
}

/// The context menu for one fstab-mounted drive: the two open actions and
/// nothing else. Unmount and Eject are deliberately absent — an fstab mount
/// needs root to unmount, and Gimbal does not offer it.
fn build_internal_drive_menu(
    process: &Weak<Process>,
    window: WindowId,
    name: &str,
    root: &Path,
) -> (gtk::Popover, Vec<gtk::Button>) {
    let popover = gtk::Popover::new();
    popover.add_css_class("gl-menu");
    let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let mut buttons = Vec::new();
    let Some(process) = process.upgrade() else {
        menu.append(&menu_note("Gimbal is closing."));
        popover.set_child(Some(&menu));
        return (popover, buttons);
    };
    append_open_actions(&menu, &popover, &process, window, name, root, &mut buttons);
    popover.set_child(Some(&menu));
    (popover, buttons)
}

fn menu_action(label: &str, accessible: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("gl-menu-item");
    button.set_child(Some(&gtk::Label::new(Some(label))));
    button.update_property(&[gtk::accessible::Property::Label(accessible)]);
    button
}

fn group_arguments(paths: &[PathBuf]) -> Option<Vec<(String, String)>> {
    let mut arguments = Vec::with_capacity(paths.len());
    for path in paths {
        let Some(text) = path.to_str() else {
            crate::log!(
                "sidebar",
                "cannot open a non-UTF-8 path in a group: {}",
                path.display()
            );
            return None;
        };
        arguments.push(("paths".to_string(), text.to_string()));
    }
    Some(arguments)
}

fn single_path_argument(path: &Path) -> Option<Vec<(String, String)>> {
    let Some(text) = path.to_str() else {
        crate::log!(
            "sidebar",
            "cannot open a non-UTF-8 path: {}",
            path.display()
        );
        return None;
    };
    Some(vec![("path".to_string(), text.to_string())])
}

fn removal_invocation(action: DriveAction, device: &str) -> Invocation {
    Invocation::new(
        action.command(),
        vec![("device".to_string(), device.to_string())],
    )
}

fn menu_note(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("gl-menu-note");
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_max_width_chars(42);
    label
}

fn mount_invocation(device: &str) -> Invocation {
    Invocation::new(
        "drive.mount",
        vec![("device".to_string(), device.to_string())],
    )
}

fn clear_children(widget: &gtk::Box) {
    while let Some(child) = widget.first_child() {
        child.unparent();
    }
}

/// The fill fraction of a filesystem, 0 when its size is unknown.
pub fn drive_fullness(total: u64, free: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (total.saturating_sub(free) as f64 / total as f64).clamp(0.0, 1.0)
    }
}

/// The drive bar's hover text: the free space and the total, both through
/// `glib::format_size` so it matches the capacity label beside the bar.
pub fn free_space_text(total: u64, free: u64) -> String {
    format!(
        "{} free of {}",
        glib::format_size(free),
        glib::format_size(total)
    )
}

struct DriveRow {
    root: gtk::Box,
    name: gtk::Label,
    bar: gtk::Box,
    fill: gtk::Box,
    percent: gtk::Label,
    capacity: gtk::Label,
    status: gtk::Label,
    cancel: gtk::Button,
    cancel_id: RefCell<Option<VolumeId>>,
    cancel_process: RefCell<Option<Weak<Process>>>,
    total: Cell<u64>,
    free: Cell<u64>,
    scale: Cell<f64>,
    bar_width: f64,
    main: bool,
}

impl DriveRow {
    fn new(name: &str, main: bool, scale: f64) -> Rc<Self> {
        let track = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        track.add_css_class("gl-drive-track");
        if main {
            track.add_css_class("main");
        }
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&track));
        let fill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        fill.add_css_class("gl-drive-fill");
        if main {
            fill.add_css_class("main");
        }
        fill.set_halign(gtk::Align::Start);
        fill.set_valign(gtk::Align::Fill);
        overlay.add_overlay(&fill);
        let percent = gtk::Label::new(None);
        percent.add_css_class("gl-drive-label");
        if main {
            percent.add_css_class("gl-main-label");
        }
        percent.set_halign(gtk::Align::Center);
        percent.set_valign(gtk::Align::Center);
        overlay.add_overlay(&percent);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("gl-drive-block");
        let name = gtk::Label::new(Some(name));
        name.add_css_class("gl-drive-name");
        name.set_xalign(0.5);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        root.append(&name);

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        bar.set_halign(gtk::Align::Center);
        bar.append(&overlay);
        let capacity = gtk::Label::new(None);
        capacity.add_css_class("gl-drive-cap");
        capacity.set_ellipsize(gtk::pango::EllipsizeMode::End);
        if main {
            capacity.add_css_class("gl-main-label");
        }
        bar.append(&capacity);
        root.append(&bar);

        let status_line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        status_line.set_halign(gtk::Align::Center);
        let status = gtk::Label::new(Some("Not mounted"));
        status.add_css_class("gl-drive-status");
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status_line.append(&status);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("gl-drive-cancel");
        cancel.set_visible(false);
        status_line.append(&cancel);
        root.append(&status_line);

        let this = Rc::new(Self {
            root,
            name,
            bar,
            fill,
            percent,
            capacity,
            status,
            cancel,
            cancel_id: RefCell::new(None),
            cancel_process: RefCell::new(None),
            total: Cell::new(0),
            free: Cell::new(0),
            scale: Cell::new(scale),
            bar_width: if main { MAIN_BAR_W } else { BAR_W },
            main,
        });
        this.bar.set_visible(false);
        this
    }

    fn install_cancel(self: &Rc<Self>, process: Weak<Process>) {
        *self.cancel_process.borrow_mut() = Some(process);
        let weak = Rc::downgrade(self);
        self.cancel.connect_clicked(move |_| {
            let Some(row) = weak.upgrade() else {
                return;
            };
            let Some(id) = row.cancel_id.borrow().clone() else {
                return;
            };
            let Some(process) = row.cancel_process.borrow().as_ref().and_then(Weak::upgrade) else {
                return;
            };
            process.volumes().cancel(&id);
            // Keep the row pending until the operation's own callback says
            // what actually happened; this only records the request.
            row.status.set_text("Cancelling…");
            row.cancel.set_visible(false);
        });
    }

    fn set_name(&self, name: &str) {
        self.name.set_text(name);
    }

    fn set_values(&self, total: u64, free: u64) {
        self.total.set(total);
        self.free.set(free);
        self.capacity.set_text(&glib::format_size(total));
        self.bar.set_visible(true);
        self.status.set_visible(false);
        self.cancel.set_visible(false);
        *self.cancel_id.borrow_mut() = None;
        self.paint();
    }

    fn set_note(&self, text: &str, detail: Option<&str>) {
        self.bar.set_visible(false);
        self.status.set_visible(true);
        self.status.set_text(text);
        self.status.set_tooltip_text(detail);
        self.cancel.set_visible(false);
        *self.cancel_id.borrow_mut() = None;
    }

    fn set_pending(&self, text: &str, name: &str, id: Option<VolumeId>, verb: &str) {
        self.bar.set_visible(false);
        self.status.set_visible(true);
        self.status.set_text(text);
        self.status
            .set_tooltip_text(Some("Waiting for the desktop volume service"));
        *self.cancel_id.borrow_mut() = id;
        self.cancel.set_visible(self.cancel_id.borrow().is_some());
        self.cancel
            .update_property(&[gtk::accessible::Property::Label(&format!(
                "Cancel {verb} {name}"
            ))]);
    }

    fn set_scale(&self, scale: f64) {
        self.scale.set(scale);
        self.paint();
    }

    fn paint(&self) {
        let total = self.total.get();
        let free = self.free.get();
        let fullness = drive_fullness(total, free);
        let scale = self.scale.get();
        let width = scaled(self.bar_width * fullness, scale).max(0);
        self.fill.set_width_request(width);
        let (fill_class, label_class) = bar_class(fullness);
        for class in BAR_FILL_CLASSES {
            self.fill.remove_css_class(class);
        }
        self.fill.add_css_class(fill_class);
        for class in BAR_LABEL_CLASSES {
            self.percent.remove_css_class(class);
        }
        self.percent.add_css_class(label_class);
        self.percent
            .set_text(&format!("{}% Full", (fullness * 100.0).round() as i32));
        // The bar and its "% Full" label are one hover target. A tooltip on
        // the bar wins over the row's own (`build_internal_row`), because GTK
        // takes the innermost widget with a tooltip.
        if total > 0 {
            self.bar
                .set_tooltip_text(Some(&free_space_text(total, free)));
        } else {
            self.bar.set_tooltip_text(None::<&str>);
        }
        if self.main {
            self.fill.add_css_class("main");
        }
    }
}

fn recent_label(path: &Path, home: &Path) -> String {
    if config::normalize_path(path) == config::normalize_path(home) {
        "Home".to_string()
    } else {
        path_label(path)
    }
}

/// The name for one mount path in the current Internal Drives list, for the
/// in-place update pass. It is present unless a rebuild raced the borrow.
fn drive_name(drives: &[InternalDrive], mount_path: &Path) -> String {
    drives
        .iter()
        .find(|drive| drive.mount_path == mount_path)
        .map(InternalDrive::name)
        .unwrap_or_else(|| path_label(mount_path))
}

fn path_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn pin_label(path: &Path, home: &Path) -> String {
    recent_label(path, home)
}

fn pin_icon(label: &str) -> &'static str {
    match label {
        "Home" => "user-home-symbolic",
        "Documents" => "folder-documents-symbolic",
        "Downloads" => "folder-download-symbolic",
        "Music" => "folder-music-symbolic",
        "Pictures" => "folder-pictures-symbolic",
        "Videos" => "folder-videos-symbolic",
        _ => "folder-symbolic",
    }
}

// -------------------------------------------------------------------------
// Pinned rows: one custom layout, absolute y, drag over the threshold only
// -------------------------------------------------------------------------

/// The row order after moving the pin at `from` to `to`: one remove/insert.
pub fn pin_order(n: usize, from: usize, to: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).filter(|&index| index != from).collect();
    if from < n && to <= order.len() {
        order.insert(to, from);
    }
    order
}

/// The live pinned-row layout: which slot the pointer is over and, indexed by
/// the row's original slot, the y every row sits at while the dragged row
/// follows the pointer.
pub fn pin_drag_layout(
    n: usize,
    row_h: i32,
    from: usize,
    pointer_y: i32,
    grab: i32,
) -> (Option<usize>, Vec<i32>) {
    if n == 0 || from >= n || row_h <= 0 {
        return (None, vec![]);
    }
    let target = (pointer_y.div_euclid(row_h)).clamp(0, (n - 1) as i32) as usize;
    let order = pin_order(n, from, target);
    let mut y = vec![0; n];
    for (slot, &row) in order.iter().enumerate() {
        y[row] = slot as i32 * row_h;
    }
    y[from] = pointer_y - grab;
    (Some(target), y)
}

struct PinDrag {
    from: usize,
    grab: i32,
    start: (f64, f64),
    bounds: (f64, f64),
    transform: (f64, f64),
    claimed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinRelease {
    Select { slot: usize },
    Open { slot: usize },
    Reorder { from: usize, to: usize },
}

/// The row a pointer at `y` (in the rows' own space) is over.
pub fn pin_slot(y: f64, row_h: i32, n: usize) -> usize {
    if n == 0 || row_h <= 0 {
        return 0;
    }
    ((y as i32).div_euclid(row_h)).clamp(0, (n - 1) as i32) as usize
}

/// The decision at release, pure: an ordinary primary click opens the pin
/// exactly once on the first release. A double-click's second release must not
/// navigate again; only a moved drag can reorder, and a drag returning to its
/// own slot is not a click.
pub fn pin_release(
    n: usize,
    row_h: i32,
    from: usize,
    pointer_y: f64,
    n_press: i32,
    moved: bool,
) -> PinRelease {
    if n == 0 || row_h <= 0 {
        return PinRelease::Select { slot: 0 };
    }
    let from = from.min(n - 1);
    if !moved {
        return if n_press <= 1 {
            PinRelease::Open { slot: from }
        } else {
            PinRelease::Select { slot: from }
        };
    }
    let to = pin_slot(pointer_y, row_h, n);
    if to == from {
        PinRelease::Select { slot: from }
    } else {
        PinRelease::Reorder { from, to }
    }
}

/// The pointer in the rows' own space: the surface position minus the window's
/// surface transform and the rows' bounds in the window (P1m's lesson).
pub fn pin_local(
    surface: (f64, f64),
    surface_transform: (f64, f64),
    bounds: (f64, f64),
) -> (f64, f64) {
    (
        surface.0 - surface_transform.0 - bounds.0,
        surface.1 - surface_transform.1 - bounds.1,
    )
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PinnedRows {
        /// Every row's y in the container, keyed by the widget itself.
        pub positions: RefCell<Vec<(gtk::Widget, f64)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PinnedRows {
        const NAME: &'static str = "GimbalPinnedRows";
        type Type = super::PinnedRows;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for PinnedRows {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().set_layout_manager(Some(PinnedRowLayout::new()));
        }
    }

    impl WidgetImpl for PinnedRows {}
}

glib::wrapper! {
    pub struct PinnedRows(ObjectSubclass<imp::PinnedRows>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl PinnedRows {
    fn new() -> Self {
        glib::Object::new::<Self>()
    }

    fn append_row(&self, row: &gtk::Box, y: f64) {
        row.insert_after(self, self.last_child().as_ref());
        self.set_y(row, y);
    }

    fn set_y(&self, row: &gtk::Box, y: f64) {
        let child: gtk::Widget = row.clone().upcast();
        {
            let mut positions = self.imp().positions.borrow_mut();
            match positions.iter_mut().find(|(widget, _)| *widget == child) {
                Some((_, slot)) => *slot = y,
                None => positions.push((child, y)),
            }
        }
        self.queue_allocate();
    }

    fn y_of_widget(&self, child: &gtk::Widget) -> f64 {
        self.imp()
            .positions
            .borrow()
            .iter()
            .find(|(widget, _)| widget == child)
            .map(|(_, y)| *y)
            .unwrap_or(0.0)
    }

    fn forget(&self, child: &gtk::Widget) {
        self.imp()
            .positions
            .borrow_mut()
            .retain(|(widget, _)| widget != child);
    }

    fn clear_rows(&self) {
        while let Some(child) = self.first_child() {
            self.forget(&child);
            child.unparent();
        }
        self.imp().positions.borrow_mut().clear();
        self.queue_allocate();
    }
}

mod layout_imp {
    use super::*;

    #[derive(Default)]
    pub struct PinnedRowLayout;

    #[glib::object_subclass]
    impl ObjectSubclass for PinnedRowLayout {
        const NAME: &'static str = "GimbalPinnedRowLayout";
        type Type = super::PinnedRowLayout;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for PinnedRowLayout {}

    impl LayoutManagerImpl for PinnedRowLayout {
        fn request_mode(&self, _widget: &gtk::Widget) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::ConstantSize
        }

        fn measure(
            &self,
            widget: &gtk::Widget,
            orientation: gtk::Orientation,
            for_size: i32,
        ) -> (i32, i32, i32, i32) {
            let rows = widget
                .downcast_ref::<PinnedRows>()
                .expect("PinnedRowLayout is only set on PinnedRows");
            let (mut minimum, mut natural) = (0, 0);
            let mut child = widget.first_child();
            while let Some(widget) = child {
                let (child_min, child_nat, _, _) = widget.measure(orientation, for_size);
                if orientation == gtk::Orientation::Vertical {
                    let y = rows.y_of_widget(&widget).round() as i32;
                    minimum = minimum.max(y + child_min);
                    natural = natural.max(y + child_nat);
                } else {
                    minimum = minimum.max(child_min);
                    natural = natural.max(child_nat);
                }
                child = widget.next_sibling();
            }
            (minimum, natural, -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, width: i32, _height: i32, _baseline: i32) {
            let rows = widget
                .downcast_ref::<PinnedRows>()
                .expect("PinnedRowLayout is only set on PinnedRows");
            let mut child = widget.first_child();
            while let Some(widget) = child {
                let y = rows.y_of_widget(&widget);
                let (_, natural, _, _) = widget.measure(gtk::Orientation::Vertical, width);
                let height = natural.max(1);
                let transform =
                    gtk::gsk::Transform::new().translate(&gtk::graphene::Point::new(0.0, y as f32));
                widget.allocate(width, height, -1, Some(transform));
                child = widget.next_sibling();
            }
        }
    }
}

glib::wrapper! {
    pub struct PinnedRowLayout(ObjectSubclass<layout_imp::PinnedRowLayout>) @extends gtk::LayoutManager;
}

impl PinnedRowLayout {
    fn new() -> Self {
        glib::Object::new::<Self>()
    }
}

struct PinnedList {
    root: gtk::Box,
    rows: PinnedRows,
    names: RefCell<Vec<PathBuf>>,
    widgets: RefCell<Vec<gtk::Box>>,
    gens: RefCell<Vec<Rc<Cell<u64>>>>,
    selected: Cell<Option<usize>>,
    selection: Rc<RefCell<SidebarSelection>>,
    scale: Cell<f64>,
    drag: RefCell<Option<PinDrag>>,
    animations: RefCell<Vec<adw::Animation>>,
    click: gtk::GestureClick,
    last_open: RefCell<Option<(PathBuf, std::time::Instant)>>,
    process: Weak<Process>,
    window: WindowId,
    home: PathBuf,
}

impl PinnedList {
    fn new(
        process: &Rc<Process>,
        window: WindowId,
        home: PathBuf,
        selection: Rc<RefCell<SidebarSelection>>,
    ) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("gl-pinned");
        let rows = PinnedRows::new();
        rows.set_hexpand(true);
        rows.set_valign(gtk::Align::Start);
        rows.set_focusable(true);
        root.append(&rows);
        // The empty part of the pinned list is a drop target of its own; the
        // rows above it have their own targets.
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 0);
        empty.add_css_class("gl-pin-empty");
        root.append(&empty);
        let click = gtk::GestureClick::new();
        let this = Rc::new(Self {
            root,
            rows,
            names: RefCell::new(Vec::new()),
            widgets: RefCell::new(Vec::new()),
            gens: RefCell::new(Vec::new()),
            selected: Cell::new(None),
            selection,
            scale: Cell::new(1.0),
            drag: RefCell::new(None),
            animations: RefCell::new(Vec::new()),
            click: click.clone(),
            last_open: RefCell::new(None),
            process: Rc::downgrade(process),
            window,
            home,
        });

        let weak = Rc::downgrade(&this);
        let drag = gtk::GestureDrag::new();
        drag.connect_drag_begin(move |gesture, x, y| {
            if let Some(this) = weak.upgrade() {
                this.begin_drag(x, y, gesture.current_event_state());
            }
        });
        let weak = Rc::downgrade(&this);
        drag.connect_drag_update(move |gesture, dx, dy| {
            if let Some(this) = weak.upgrade() {
                this.update_drag(gesture, dx, dy);
            }
        });
        let weak = Rc::downgrade(&this);
        drag.connect_drag_end(move |gesture, dx, dy| {
            if let Some(this) = weak.upgrade() {
                this.end_drag(gesture, dx, dy);
            }
        });
        let weak = Rc::downgrade(&this);
        drag.connect_cancel(move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.cancel_drag();
            }
        });
        this.rows.add_controller(drag);

        let weak = Rc::downgrade(&this);
        let click = this.click.clone();
        click.set_button(1);
        click.connect_released(move |gesture, n_press, _, y| {
            if let Some(this) = weak.upgrade() {
                this.clicked(n_press, y, gesture.current_event_state());
            }
        });
        this.rows.add_controller(click);

        let weak = Rc::downgrade(&this);
        let right = gtk::GestureClick::new();
        right.set_button(3);
        right.connect_pressed(move |_, _, x, y| {
            if let Some(this) = weak.upgrade() {
                this.show_context_menu(x, y);
            }
        });
        this.rows.add_controller(right);
        dnd::attach_pin_target(&this.root, this.process.clone(), window);
        this
    }

    fn row_h(&self) -> i32 {
        scaled(PIN_ROW_H, self.scale.get())
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.names.borrow().clone()
    }

    fn names_len(&self) -> usize {
        self.names.borrow().len()
    }

    fn rebuild(&self, paths: &[PathBuf]) {
        *self.selection.borrow_mut() = SidebarSelection::default();
        self.animations.borrow_mut().clear();
        *self.drag.borrow_mut() = None;
        self.rows.clear_rows();
        *self.names.borrow_mut() = paths.to_vec();
        let row_h = self.row_h();
        let mut widgets = Vec::with_capacity(paths.len());
        let mut gens = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            row.add_css_class("gl-pinned-row");
            row.set_size_request(-1, row_h);
            row.set_tooltip_text(Some(&path.display().to_string()));
            if self.selected.get() == Some(index) {
                row.add_css_class("sel");
            }
            let label = pin_label(path, &self.home);
            row.append(&gtk::Image::from_icon_name(pin_icon(&label)));
            let name = gtk::Label::new(Some(&label));
            name.set_hexpand(true);
            name.set_xalign(0.0);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&name);
            self.rows.append_row(&row, (index as i32 * row_h) as f64);
            let pin = path.clone();
            dnd::attach_folder_target(
                &row,
                self.process.clone(),
                self.window,
                Rc::new(move || Some(pin.clone())),
                None,
                None,
            );
            widgets.push(row);
            gens.push(Rc::new(Cell::new(0)));
        }
        *self.widgets.borrow_mut() = widgets;
        *self.gens.borrow_mut() = gens;
        self.rows.set_size_request(-1, paths.len() as i32 * row_h);
        if self
            .selected
            .get()
            .is_some_and(|index| index >= paths.len())
        {
            self.selected.set(None);
        }
        self.paint_selection();
    }

    fn set_scale(&self, scale: f64) {
        self.scale.set(scale);
        let row_h = self.row_h();
        self.animations.borrow_mut().clear();
        let widgets = self.widgets.borrow();
        for (index, row) in widgets.iter().enumerate() {
            self.bump_gen(index);
            row.set_size_request(-1, row_h);
            self.rows.set_y(row, (index as i32 * row_h) as f64);
        }
        self.rows
            .set_size_request(-1, self.names_len() as i32 * row_h);
    }

    fn select_for(&self, folder: &Path, home: &Path) {
        let target = config::normalize_path(folder);
        let index = self
            .paths()
            .iter()
            .position(|pin| config::normalize_path(&config::expand_home(pin, home)) == target);
        self.select(index);
    }

    fn select(&self, slot: Option<usize>) {
        let slot = slot.filter(|index| *index < self.names_len());
        self.selected.set(slot);
        self.paint_selection();
    }

    fn paint_selection(&self) {
        let selection = self.selection.borrow();
        let active = selection.list == Some(SidebarList::Pinned) && !selection.selected.is_empty();
        for (index, row) in self.widgets.borrow().iter().enumerate() {
            row.remove_css_class("sel");
            let marked = if active {
                selection.selected.contains(&index)
            } else {
                self.selected.get() == Some(index)
            };
            if marked {
                row.add_css_class("sel");
            }
        }
    }

    fn clicked(&self, n_press: i32, y: f64, state: gtk::gdk::ModifierType) {
        let n = self.names_len();
        let row_h = self.row_h();
        if n == 0 || y < 0.0 {
            return;
        }
        let slot = pin_slot(y, row_h, n);
        let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
        if ctrl || shift {
            let click = if ctrl {
                SidebarClick::Toggle
            } else {
                SidebarClick::Range
            };
            let next = {
                let current = self.selection.borrow();
                sidebar_selection_after(SidebarList::Pinned, &current, slot, n, click)
            };
            *self.selection.borrow_mut() = next;
            self.paint_selection();
            // As in Recent: only a selecting click takes keyboard focus.
            self.rows.grab_focus();
            return;
        }

        *self.selection.borrow_mut() = SidebarSelection::default();
        match pin_release(n, row_h, slot, y, n_press, false) {
            PinRelease::Open { slot } => self.open_once(slot),
            PinRelease::Select { slot } => self.select(Some(slot)),
            PinRelease::Reorder { .. } => {}
        }
    }

    /// A rebuilt row list can reset GTK's press count between a double-click's
    /// two releases. Keep one short per-slot guard so the second release never
    /// produces a second history entry.
    fn open_once(&self, slot: usize) {
        let Some(path) = self.names.borrow().get(slot).cloned() else {
            return;
        };
        let now = std::time::Instant::now();
        {
            let last_open = self.last_open.borrow();
            if let Some((last, at)) = last_open.as_ref()
                && *last == path
                && now.duration_since(*at) < std::time::Duration::from_millis(450)
            {
                drop(last_open);
                self.select(Some(slot));
                return;
            }
        }
        *self.last_open.borrow_mut() = Some((path, now));
        self.select(Some(slot));
        self.open_slot(slot);
    }

    fn open_slot(&self, slot: usize) {
        let Some(path) = self.names.borrow().get(slot).cloned() else {
            return;
        };
        if let Some(process) = self.process.upgrade() {
            process.nav_go_path(self.window, path);
        }
    }

    fn show_context_menu(&self, x: f64, y: f64) {
        // No Pin / Unpin (or new tab) in the file chooser: pins are a config
        // write and a picker has one tab.
        if self
            .process
            .upgrade()
            .is_none_or(|process| process.is_portal())
        {
            return;
        }
        let n = self.names_len();
        let row_h = self.row_h();
        if n == 0 || y < 0.0 || row_h <= 0 {
            return;
        }
        let slot = pin_slot(y, row_h, n);
        let (next, menu) = {
            let current = self.selection.borrow();
            sidebar_right_click(SidebarList::Pinned, &current, slot, n)
        };
        *self.selection.borrow_mut() = next;
        self.paint_selection();

        let popover = gtk::Popover::new();
        popover.add_css_class("gl-menu");
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        match menu {
            SidebarMenu::Group => {
                let paths: Vec<PathBuf> = {
                    let selection = self.selection.borrow();
                    let names = self.names.borrow();
                    selection
                        .selected
                        .iter()
                        .filter_map(|index| names.get(*index))
                        .map(|path| config::expand_home(path, &self.home))
                        .collect()
                };
                let button =
                    menu_action("Open in New Group", "Open the selected pins in a new group");
                let popover_for_button = popover.clone();
                let process = self.process.clone();
                let window = self.window;
                button.connect_clicked(move |_| {
                    popover_for_button.popdown();
                    let Some(arguments) = group_arguments(&paths) else {
                        return;
                    };
                    if let Some(process) = process.upgrade() {
                        process.dispatch_for_window(
                            window,
                            Caller::Ui,
                            Invocation::new("group.open", arguments),
                        );
                    }
                });
                content.append(&button);
            }
            SidebarMenu::Single => {
                let Some(path) = self.names.borrow().get(slot).cloned() else {
                    return;
                };
                let unpin = menu_action("Unpin", &format!("Unpin {}", path.display()));
                let popover_for_unpin = popover.clone();
                let process = self.process.clone();
                let window = self.window;
                let unpin_path = path.clone();
                unpin.connect_clicked(move |_| {
                    popover_for_unpin.popdown();
                    let Some(path) = unpin_path.to_str().map(str::to_string) else {
                        crate::log!("pins", "cannot unpin a non-UTF-8 path");
                        return;
                    };
                    if let Some(process) = process.upgrade() {
                        process.dispatch_for_window(
                            window,
                            Caller::Ui,
                            Invocation::new("pins.remove", vec![("path".to_string(), path)]),
                        );
                    }
                });
                content.append(&unpin);

                let expanded = config::expand_home(&path, &self.home);
                let new_tab = menu_action(
                    "Open in New Tab",
                    &format!("Open {} in a new tab", expanded.display()),
                );
                let popover_for_tab = popover.clone();
                let process = self.process.clone();
                let window = self.window;
                new_tab.connect_clicked(move |_| {
                    popover_for_tab.popdown();
                    let Some(arguments) = single_path_argument(&expanded) else {
                        return;
                    };
                    if let Some(process) = process.upgrade() {
                        process.dispatch_for_window(
                            window,
                            Caller::Ui,
                            Invocation::new("tab.new", arguments),
                        );
                    }
                });
                content.append(&new_tab);
            }
        }
        popover.set_child(Some(&content));
        popover.set_parent(&self.rows);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());
        crate::popup::show(&popover);
    }

    fn dispatch(&self, invocation: Invocation) {
        if let Some(process) = self.process.upgrade() {
            process.dispatch_for_window(self.window, Caller::Ui, invocation);
        }
    }

    fn begin_drag(&self, x: f64, y: f64, state: gtk::gdk::ModifierType) {
        if state
            .intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK)
        {
            *self.drag.borrow_mut() = None;
            return;
        }
        let n = self.names_len();
        let row_h = self.row_h();
        if n == 0 || row_h <= 0 || y < 0.0 {
            return;
        }
        let from = pin_slot(y, row_h, n);
        let transform = self
            .rows
            .native()
            .map(|native| native.surface_transform())
            .unwrap_or((0.0, 0.0));
        let bounds = self
            .rows
            .root()
            .and_then(|root| self.rows.compute_bounds(&root))
            .map(|bounds| (bounds.x() as f64, bounds.y() as f64))
            .unwrap_or((0.0, 0.0));
        let grab = y - from as f64 * row_h as f64;
        *self.drag.borrow_mut() = Some(PinDrag {
            from,
            grab: grab.round() as i32,
            start: (x, y),
            bounds,
            transform,
            claimed: false,
        });
    }

    fn update_drag(&self, gesture: &gtk::GestureDrag, dx: f64, dy: f64) {
        let Some(mut drag) = self.drag.borrow_mut().take() else {
            return;
        };
        let local = match gesture.current_event().and_then(|event| event.position()) {
            Some((sx, sy)) => pin_local((sx, sy), drag.transform, drag.bounds),
            None => (drag.start.0 + dx, drag.start.1 + dy),
        };
        let moved = self.rows.drag_check_threshold(
            0,
            0,
            (local.0 - drag.start.0).round() as i32,
            (local.1 - drag.start.1).round() as i32,
        );
        if !drag.claimed && moved && gesture.set_state(gtk::EventSequenceState::Claimed) {
            drag.claimed = true;
            self.click.set_state(gtk::EventSequenceState::Denied);
            let widgets = self.widgets.borrow();
            if let Some(row) = widgets.get(drag.from).cloned() {
                drop(widgets);
                if self.rows.last_child().as_ref() != Some(row.clone().upcast_ref()) {
                    let last = self.rows.last_child();
                    row.insert_after(&self.rows, last.as_ref());
                }
            }
            self.bump_gen(drag.from);
            crate::log!(
                "pins",
                "dragging '{}' from slot {}",
                self.names.borrow()[drag.from].display(),
                drag.from
            );
        }
        if !drag.claimed {
            *self.drag.borrow_mut() = Some(drag);
            return;
        }
        let n = self.names_len();
        let row_h = self.row_h();
        let (target, y) = pin_drag_layout(n, row_h, drag.from, local.1.round() as i32, drag.grab);
        self.layout_drag(drag.from, &y, row_h);
        crate::log!("pins", "drag over slot {target:?}");
        *self.drag.borrow_mut() = Some(drag);
    }

    fn layout_drag(&self, dragged: usize, y: &[i32], row_h: i32) {
        let widgets = self.widgets.borrow();
        for (index, row) in widgets.iter().enumerate() {
            let desired = y.get(index).copied().unwrap_or(index as i32 * row_h);
            if index == dragged {
                self.rows.set_y(row, desired as f64);
            } else {
                let current = self
                    .rows
                    .y_of_widget(&row.clone().upcast::<gtk::Widget>())
                    .round() as i32;
                if current != desired {
                    self.slide_y(index, row, desired);
                }
            }
        }
    }

    fn bump_gen(&self, row: usize) {
        if let Some(generation) = self.gens.borrow().get(row) {
            generation.set(generation.get() + 1);
        }
    }

    fn slide_y(&self, row: usize, widget: &gtk::Box, to: i32) {
        let start = self
            .rows
            .y_of_widget(&widget.clone().upcast::<gtk::Widget>());
        if (start - to as f64).abs() < 0.5 {
            self.rows.set_y(widget, to as f64);
            return;
        }
        let generation_cell = self.gens.borrow()[row].clone();
        let generation = generation_cell.get() + 1;
        generation_cell.set(generation);
        let rows = self.rows.clone();
        let widget = widget.clone();
        let animation_widget = widget.clone();
        let target = adw::CallbackAnimationTarget::new(move |value| {
            if generation_cell.get() != generation {
                return;
            }
            let y = start + (to as f64 - start) * value;
            rows.set_y(&widget, y);
        });
        let animation =
            adw::TimedAnimation::new(&animation_widget, 0.0, 1.0, motion::ms(150), target);
        self.animations
            .borrow_mut()
            .push(animation.clone().upcast());
        animation.play();
    }

    fn end_drag(&self, gesture: &gtk::GestureDrag, dx: f64, dy: f64) {
        let Some(drag) = self.drag.borrow_mut().take() else {
            return;
        };
        let local = match gesture.current_event().and_then(|event| event.position()) {
            Some((sx, sy)) => pin_local((sx, sy), drag.transform, drag.bounds),
            None => (drag.start.0 + dx, drag.start.1 + dy),
        };
        let n = self.names_len();
        let row_h = self.row_h();
        let release = pin_release(n, row_h, drag.from, local.1, 1, drag.claimed);
        self.settle();
        if let PinRelease::Reorder { from, to } = release {
            crate::log!(
                "pins",
                "moving '{}' from slot {from} to {to}",
                self.names.borrow()[from].display()
            );
            self.dispatch(Invocation::new(
                "pins.move",
                vec![
                    ("from".to_string(), from.to_string()),
                    ("to".to_string(), to.to_string()),
                ],
            ));
        }
    }

    fn cancel_drag(&self) {
        self.drag.borrow_mut().take();
        self.settle();
    }

    fn settle(&self) {
        self.animations.borrow_mut().clear();
        let row_h = self.row_h();
        let widgets = self.widgets.borrow();
        let mut sibling: Option<gtk::Widget> = None;
        for (index, row) in widgets.iter().enumerate() {
            row.insert_after(&self.rows, sibling.as_ref());
            self.bump_gen(index);
            self.slide_y(index, row, index as i32 * row_h);
            sibling = Some(row.clone().upcast());
        }
        drop(widgets);
        self.paint_selection();
        self.rows
            .set_size_request(-1, self.names_len() as i32 * row_h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fullness_class(total: u64, free: u64) -> (&'static str, &'static str) {
        bar_class(drive_fullness(total, free))
    }

    #[test]
    fn drive_fullness_classes_at_the_edges() {
        assert_eq!(fullness_class(1000, 1000), ("bar-lv0", "bar-label-lo"));
        assert_eq!(fullness_class(1000, 500), ("bar-lv5", "bar-label-hi"));
        assert_eq!(fullness_class(1000, 60), ("bar-lv9", "bar-label-hi"));
        assert_eq!(fullness_class(1000, 50), ("bar-full", "bar-label-err"));
        assert_eq!(fullness_class(1000, 0), ("bar-full", "bar-label-err"));
        assert_eq!(drive_fullness(0, 0), 0.0);
    }

    #[test]
    fn the_drive_tooltip_shows_free_of_total() {
        assert_eq!(
            free_space_text(964_200_000_000, 123_400_000_000),
            "123.4\u{a0}GB free of 964.2\u{a0}GB"
        );
        assert_eq!(
            free_space_text(1_000_000_000, 500_000_000),
            "500.0\u{a0}MB free of 1.0\u{a0}GB"
        );
        assert_eq!(free_space_text(0, 0), "0 bytes free of 0 bytes");
    }

    #[test]
    fn recent_labels_use_the_folder_name_and_home_is_home() {
        let home = Path::new("/home/kyle");
        assert_eq!(recent_label(home, home), "Home");
        assert_eq!(
            recent_label(Path::new("/tmp/gimbal-p2q"), home),
            "gimbal-p2q"
        );
        assert_eq!(recent_label(Path::new("/"), home), "/");
    }

    #[test]
    fn every_pin_reorder_moves_exactly_one_row() {
        for n in 1..=7 {
            for from in 0..n {
                for to in 0..n {
                    let order = pin_order(n, from, to);
                    let mut sorted = order.clone();
                    sorted.sort_unstable();
                    assert_eq!(sorted, (0..n).collect::<Vec<_>>());
                    assert_eq!(order[to], from);
                    let others: Vec<usize> =
                        order.iter().copied().filter(|&row| row != from).collect();
                    let expected: Vec<usize> = (0..n).filter(|&row| row != from).collect();
                    assert_eq!(others, expected);
                }
            }
        }
    }

    #[test]
    fn only_a_past_threshold_drag_reorders_and_a_release_opens_once() {
        let h = 44;
        assert_eq!(
            pin_release(7, h, 0, 2.0 * h as f64 + 10.0, 1, true),
            PinRelease::Reorder { from: 0, to: 2 }
        );
        // An ordinary first release opens. A double-click's second release is
        // not a second navigation.
        assert_eq!(
            pin_release(7, h, 4, 4.0 * h as f64 + 10.0, 1, false),
            PinRelease::Open { slot: 4 }
        );
        assert_eq!(
            pin_release(7, h, 4, 4.0 * h as f64 + 10.0, 2, false),
            PinRelease::Select { slot: 4 }
        );
        assert_eq!(
            pin_release(7, h, 3, 3.0 * h as f64 + 10.0, 1, false),
            PinRelease::Open { slot: 3 }
        );
        // A moved drag returning to its original row never becomes a click or
        // a reorder.
        assert_eq!(
            pin_release(7, h, 3, 3.0 * h as f64 + 10.0, 1, true),
            PinRelease::Select { slot: 3 }
        );
        assert_eq!(
            pin_release(7, h, 3, 3.0 * h as f64 + 10.0, 2, true),
            PinRelease::Select { slot: 3 }
        );
    }

    #[test]
    fn drag_layout_uses_original_row_indices() {
        let h = 44;
        for from in 0..5usize {
            for to in 0..5usize {
                let (target, y) = pin_drag_layout(5, h, from, to as i32 * h + 10, 10);
                assert_eq!(target, Some(to));
                assert_eq!(y[from], to as i32 * h);
                let order = pin_order(5, from, to);
                for (slot, &row) in order.iter().enumerate() {
                    if row != from {
                        assert_eq!(y[row], slot as i32 * h);
                    }
                }
            }
        }
    }

    #[test]
    fn a_plain_sidebar_click_clears_and_moves_the_anchor() {
        let mut state = SidebarSelection {
            list: Some(SidebarList::Pinned),
            selected: BTreeSet::from([0, 2, 3]),
            anchor: 0,
        };
        state = sidebar_selection_after(SidebarList::Pinned, &state, 1, 5, SidebarClick::Plain);
        assert!(state.selected.is_empty());
        assert_eq!(state.anchor, 1);
        assert_eq!(state.list, Some(SidebarList::Pinned));
    }

    #[test]
    fn ctrl_click_toggles_and_moves_the_anchor_without_navigating() {
        let mut state = SidebarSelection {
            list: Some(SidebarList::Recent),
            ..SidebarSelection::default()
        };
        state = sidebar_selection_after(SidebarList::Recent, &state, 2, 5, SidebarClick::Toggle);
        assert_eq!(state.selected, BTreeSet::from([2]));
        assert_eq!(state.anchor, 2);

        state = sidebar_selection_after(SidebarList::Recent, &state, 4, 5, SidebarClick::Toggle);
        assert_eq!(state.selected, BTreeSet::from([2, 4]));
        assert_eq!(state.anchor, 4);

        state = sidebar_selection_after(SidebarList::Recent, &state, 2, 5, SidebarClick::Toggle);
        assert_eq!(state.selected, BTreeSet::from([4]));
        assert_eq!(state.anchor, 2);
    }

    #[test]
    fn shift_click_selects_the_range_from_the_last_clicked_row() {
        let mut state = SidebarSelection {
            list: Some(SidebarList::Pinned),
            ..SidebarSelection::default()
        };
        state = sidebar_selection_after(SidebarList::Pinned, &state, 3, 6, SidebarClick::Plain);
        state = sidebar_selection_after(SidebarList::Pinned, &state, 1, 6, SidebarClick::Range);
        assert_eq!(state.selected, BTreeSet::from([1, 2, 3]));
        assert_eq!(state.anchor, 3);

        state = sidebar_selection_after(SidebarList::Pinned, &state, 5, 6, SidebarClick::Range);
        assert_eq!(state.selected, BTreeSet::from([3, 4, 5]));
        assert_eq!(state.anchor, 3);
    }

    #[test]
    fn selecting_in_the_other_list_starts_a_fresh_selection() {
        let pinned = SidebarSelection {
            list: Some(SidebarList::Pinned),
            selected: BTreeSet::from([0, 1]),
            anchor: 1,
        };
        let recent =
            sidebar_selection_after(SidebarList::Recent, &pinned, 3, 5, SidebarClick::Toggle);
        assert_eq!(recent.list, Some(SidebarList::Recent));
        assert_eq!(recent.selected, BTreeSet::from([3]));
        assert_eq!(recent.anchor, 3);

        let back = sidebar_selection_after(SidebarList::Pinned, &recent, 2, 5, SidebarClick::Plain);
        assert_eq!(back.list, Some(SidebarList::Pinned));
        assert!(back.selected.is_empty());
        assert_eq!(back.anchor, 2);
    }

    #[test]
    fn a_click_past_the_end_changes_nothing() {
        let state = SidebarSelection {
            list: Some(SidebarList::Pinned),
            selected: BTreeSet::from([1]),
            anchor: 1,
        };
        assert_eq!(
            sidebar_selection_after(SidebarList::Pinned, &state, 9, 3, SidebarClick::Plain,),
            state
        );
        assert_eq!(
            sidebar_right_click(SidebarList::Pinned, &state, 9, 3),
            (state.clone(), SidebarMenu::Single)
        );
    }

    #[test]
    fn right_click_inside_a_multi_selection_keeps_the_group_menu() {
        let state = SidebarSelection {
            list: Some(SidebarList::Pinned),
            selected: BTreeSet::from([1, 3, 4]),
            anchor: 3,
        };
        assert_eq!(
            sidebar_right_click(SidebarList::Pinned, &state, 3, 6),
            (state.clone(), SidebarMenu::Group)
        );
    }

    #[test]
    fn right_click_outside_or_with_one_selected_shows_the_single_menu() {
        let multi = SidebarSelection {
            list: Some(SidebarList::Pinned),
            selected: BTreeSet::from([1, 3]),
            anchor: 3,
        };
        let (outside, menu) = sidebar_right_click(SidebarList::Pinned, &multi, 5, 6);
        assert_eq!(menu, SidebarMenu::Single);
        assert_eq!(outside.selected, BTreeSet::from([5]));
        assert_eq!(outside.anchor, 5);

        let single = SidebarSelection {
            list: Some(SidebarList::Recent),
            selected: BTreeSet::from([2]),
            anchor: 2,
        };
        let (again, menu) = sidebar_right_click(SidebarList::Recent, &single, 2, 6);
        assert_eq!(menu, SidebarMenu::Single);
        assert_eq!(again.selected, BTreeSet::from([2]));

        let empty = SidebarSelection::default();
        let (clicked, menu) = sidebar_right_click(SidebarList::Recent, &empty, 4, 6);
        assert_eq!(menu, SidebarMenu::Single);
        assert_eq!(clicked.list, Some(SidebarList::Recent));
        assert_eq!(clicked.selected, BTreeSet::from([4]));
    }
}
