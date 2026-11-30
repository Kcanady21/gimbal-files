// SPDX-License-Identifier: GPL-3.0-or-later
//! The live folder grid: `DirectoryList` -> hidden filter -> `SortListModel` ->
//! `MultiSelection` -> `GridView`, with the spike's cell and the P1e column cap.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use gtk::gdk;
use gtk::gdk::prelude::*;
use gtk::gio;
use gtk::glib;
use gtk::graphene;
use gtk::prelude::*;

use fm_core::archive::{ArchiveIndex, Entry, ReadOptions};
use fm_core::config::{SortBy, SortOrder, SortRule, ViewMode};
use fm_core::folder_size::RootIdentity;
use fm_core::preview::{self as core_preview, FileRevision};
use fm_core::workspace::{FileSelection, TabId, WindowId};

use crate::app::Process;
use crate::dnd::{self, DragItem};
use crate::file_icon::{self, FileIcon};
use crate::folder::archive as folder_archive;
use crate::folder::{
    ClickRequest, GridKey, KeyboardFocus, NavMode, RubberRect, SelectionEntry, StatusLine, cell_at,
    click_request, clip_rect, details_text, drag_passes_threshold, entry_visible, is_hidden_name,
    keyboard_move, list, nav_mode, normalize_rect, rubber_hits, size, sort, visible_page_rows,
};
use crate::look::icons::{self, MockupIcon};
use crate::look::tokens::*;

/// How long after a change Gimbal first compares GTK's listing with the disk,
/// and how long it waits before treating a disagreement as a stall.
const STALL_FIRST: Duration = Duration::from_millis(800);
const STALL_SECOND: Duration = Duration::from_millis(1500);

/// Whether any changed name is listed when it's gone from disk, or missing
/// from the list when it's on disk. Each pair is (listed, on disk).
fn listing_disagrees(checks: &[(bool, bool)]) -> bool {
    checks.iter().any(|(listed, on_disk)| listed != on_disk)
}
use crate::thumbs::{self, ThumbKey, ThumbKind, Thumbnailer};

const MAX_COLUMNS: u32 = 64;
const ANCHOR_DEBOUNCE_MS: u64 = 300;
const THUMB_POLL_MS: u64 = 30;
const ARCHIVE_POLL_MS: u64 = 30;
const ARCHIVE_CHANGE_MS: u64 = 200;

/// The `max-columns` cap for a grid viewport `view_w` wide: how many columns fit
/// at the minimum cell width, plus one. A cap one above what fits never binds,
/// while keeping the pool near the number of cells actually on screen. Never
/// pass `G_MAXUINT`: it makes the grid keep billions of cells (P1e).
pub fn max_columns(view_w: i32, scale: f64) -> i32 {
    let cell = scaled(CELL_W, scale).max(1);
    let gap = scaled(GAP_XL, scale);
    (((view_w + gap) / (cell + gap)).max(1) + 1).clamp(1, MAX_COLUMNS as i32)
}

/// One grid row the file chooser may hide: a `gio::FileInfo` for a listed name.
pub type GridItem<'a> = &'a gio::FileInfo;

/// The rules a file chooser adds to its own grid on top of the hidden-files
/// switch: folders-only mode, and the active file-type filter. It answers from
/// the row's `gio::FileInfo` alone, and it runs inside GTK's model machinery on
/// every re-decide, so it must be cheap, total and free of side effects — never
/// a stat, never a dialog, never this view again.
///
/// Only a picker's grid ever holds one: see [`FolderView::set_grid_filter`].
pub type GridFilter = Rc<dyn Fn(GridItem<'_>) -> bool>;

pub struct FolderView {
    /// The visible root: the administrator banner above the grid body.
    root: gtk::Box,
    body: gtk::Overlay,
    banner: adw::Banner,
    scroller: gtk::ScrolledWindow,
    list_scroller: gtk::ScrolledWindow,
    /// The two presenters of the one model chain. `stack` is the scroller's
    /// child; the setting decides which page is visible.
    stack: gtk::Stack,
    grid: gtk::GridView,
    list: gtk::ColumnView,
    /// The list's columns, in header order, paired with the sort each asks
    /// for when it is clicked.
    list_columns: RefCell<Vec<(SortBy, gtk::ColumnViewColumn)>>,
    /// The realised list cells and their model positions, so the anchor and
    /// the drop mask can measure rows without GTK's private row widget.
    list_cells: RefCell<Vec<(gtk::Widget, u32)>>,
    /// The app-wide `[view] mode`, as this view last applied it.
    mode: Cell<ViewMode>,
    /// Set while `apply_selection` changes the model, so the model's own
    /// `selection-changed` does not read it as a pointer gesture.
    applying_selection: Cell<bool>,
    /// GTK's listing of the shown folder. Replaced by a fresh list on reload:
    /// a `GtkDirectoryList` whose event queue has stalled never recovers
    /// (see `watch_folder`).
    dir_list: RefCell<gtk::DirectoryList>,
    dir_list_handlers: RefCell<Vec<glib::SignalHandlerId>>,
    /// The archive row source. The filter's base model switches between
    /// `dir_list` and this store; everything above the filter is unchanged.
    archive_store: gio::ListStore,
    archive: RefCell<Option<ArchiveView>>,
    archive_worker: RefCell<Option<ArchiveWorker>>,
    archive_poll: RefCell<Option<glib::SourceId>>,
    archive_watch: RefCell<Option<(PathBuf, gio::FileMonitor)>>,
    archive_gen: Cell<u64>,
    archive_change_gen: Cell<u64>,
    filtered: gtk::FilterListModel,
    /// This view, for handlers wired to a replacement `dir_list`.
    me: RefCell<Weak<FolderView>>,
    /// Gimbal's own watch on the shown folder. It only notices when GTK's
    /// listing has stopped applying changes; it never edits the list.
    watch: RefCell<Option<gio::FileMonitor>>,
    /// Names changed since the last stall check.
    stall_names: RefCell<Vec<OsString>>,
    stall_gen: Cell<u64>,
    sorted: gtk::SortListModel,
    selection: gtk::MultiSelection,
    status: Rc<StatusLine>,
    error: gtk::Label,
    error_back: gtk::Button,
    error_box: gtk::Box,
    process: Weak<Process>,
    window: WindowId,
    /// The tab this grid shows, when it is a split tile. A click or a scroll
    /// anchor then names that tab before the model acts on "the focused tab".
    tab: Option<TabId>,
    /// A split tile only writes the one status line while it is the focused
    /// tile; the single folder view has no gate.
    status_gate: Rc<Cell<bool>>,
    /// The file-chooser picker's grid (P2am): no item or background menus, no
    /// drag source and no drop targets, so nothing on disk can change from it.
    read_only: bool,

    current: RefCell<Option<PathBuf>>,
    sort_rule: Rc<Cell<SortRule>>,
    /// This view's copy of the `[view] show_hidden` setting. The filter reads
    /// it on every decision; `set_show_hidden` updates it and re-decides in
    /// place. New views start from the config (`Process::show_hidden`).
    show_hidden: Rc<Cell<bool>>,
    /// The file chooser's own rules, on top of the hidden-files switch: its
    /// folders-only mode and the active file-type filter. Only a picker's grid
    /// ever holds one (`set_grid_filter`); every grid the main app builds leaves
    /// it `None`, so nothing about a normal window changes.
    grid_filter: Rc<RefCell<Option<GridFilter>>>,
    started: Cell<Instant>,
    first_logged: Cell<bool>,
    loaded: Cell<bool>,

    /// The model's selection, applied again when a listing finishes.
    wanted: RefCell<Vec<OsString>>,
    selected: Cell<usize>,
    index: RefCell<HashMap<OsString, u32>>,
    counts: Cell<(u64, u64)>,

    /// The per-folder anchor, kept for a back or a tab switch. A new folder
    /// (nav.go or nav.up) always opens at the top.
    anchors: RefCell<HashMap<PathBuf, OsString>>,
    pending_anchor: RefCell<Option<OsString>>,
    scroll_top: Cell<bool>,

    scale: Rc<Cell<f64>>,
    cell_positions: Rc<RefCell<Vec<(gtk::Widget, u32)>>>,
    /// The default-app change listener id, disconnected when this view drops.
    icon_watch: Cell<Option<u64>>,
    scroll_gen: Cell<u64>,
    settle_pending: Rc<Cell<bool>>,
    cap_pending: Rc<Cell<bool>>,
    /// Set by a right press on a cell so the scroller's background gesture
    /// does not open a second menu for the same press.
    context_on_item: Rc<Cell<bool>>,
    /// The rubber-band rectangle is parented once in a transparent overlay
    /// layer; only its position, size and visibility change during a drag.
    rubber_layer: gtk::Fixed,
    rubber_rect: gtk::Box,
    rubber: RefCell<Option<RubberDrag>>,
    /// The keyboard's place in the visible order. It is a file name and
    /// separate from the model's selection, so applying a model selection never
    /// looks like a new user move and a re-sort never moves it to another file.
    cursor: RefCell<KeyboardFocus>,
    thumbnails: Rc<RefCell<Thumbnailer>>,
    thumb_bindings: RefCell<HashMap<u64, ThumbBinding>>,
    /// The list's thumbnails, keyed by the same tokens as the grid's. A list
    /// icon is a bare `gtk::Image`, not a grid cell.
    list_thumb_bindings: RefCell<HashMap<u64, ListThumbBinding>>,
    thumb_poll: RefCell<Option<glib::SourceId>>,

    size_service: Rc<size::Service>,
    cell_bindings: RefCell<HashMap<gtk::Widget, CellBinding>>,
    size_hover: RefCell<Option<SizeHover>>,
    size_hover_delay: RefCell<size::HoverDelay>,
    size_active: RefCell<Option<SizeActive>>,
    size_poll: RefCell<Option<glib::SourceId>>,
    /// Makes superseded hover timers, retries and results harmless.
    size_gen: Cell<u64>,
    size_hover_gen: Cell<u64>,
}

#[derive(Clone)]
struct CellBinding {
    name: OsString,
    display_name: String,
    modified: String,
    revision: FileRevision,
    root: RootIdentity,
    details: String,
    folder: bool,
}

/// One rubber-band gesture in this viewport. It starts on an empty-space
/// press; a press on a cell belongs to that cell's existing drag source.
struct RubberDrag {
    start: (f64, f64),
    tab: TabId,
    folder: PathBuf,
    started: bool,
}

#[derive(Clone)]
struct SizeHover {
    cell: gtk::Widget,
    generation: u64,
}

struct SizeActive {
    cell: gtk::Widget,
    model: size::TooltipModel,
    started: Option<size::Started>,
    last_progress_version: u64,
    progress_throttle: size::ProgressThrottle,
    generation: u64,
    retry_pending: bool,
    keyboard: bool,
}

struct ThumbBinding {
    cell: glib::WeakRef<gtk::Widget>,
    item: glib::WeakRef<gtk::ListItem>,
    name: OsString,
    revision: FileRevision,
}

struct ListThumbBinding {
    image: glib::WeakRef<gtk::Image>,
    item: glib::WeakRef<gtk::ListItem>,
    name: OsString,
    revision: FileRevision,
}

/// The archive this view currently lists, and the folder inside it.
struct ArchiveView {
    archive: PathBuf,
    inner: PathBuf,
    index: Option<Arc<ArchiveIndex>>,
}

/// Why an archive could not be listed. A 7z whose names are encrypted is the
/// only case a password can fix, so it gets its own arm.
enum ArchiveLoadError {
    Password { wrong: bool },
    Other(String),
}

/// One `archive::list` running on a worker thread. The generation makes a
/// result from a folder the user already left harmless.
struct ArchiveWorker {
    generation: u64,
    key: folder_archive::CacheKey,
    cancel: Arc<AtomicBool>,
    receiver: Receiver<(
        u64,
        folder_archive::CacheKey,
        Result<Arc<ArchiveIndex>, ArchiveLoadError>,
    )>,
}

impl FolderView {
    pub fn new(
        process: &Rc<Process>,
        window: WindowId,
        status: Rc<StatusLine>,
        scale: f64,
        tab: Option<TabId>,
        status_gate: Option<Rc<Cell<bool>>>,
    ) -> Rc<Self> {
        let default_rule = SortRule {
            by: SortBy::Name,
            order: SortOrder::Ascending,
            folders_first: true,
        };
        let sort_rule = Rc::new(Cell::new(default_rule));
        let attributes = sort::attributes(default_rule);
        let dir_list = gtk::DirectoryList::new(Some(attributes.as_str()), None::<&gio::File>);
        let archive_store = gio::ListStore::new::<gio::FileInfo>();

        let show_hidden = Rc::new(Cell::new(process.show_hidden()));
        let grid_filter: Rc<RefCell<Option<GridFilter>>> = Rc::new(RefCell::new(None));
        let filter = gtk::CustomFilter::new({
            let show_hidden = show_hidden.clone();
            let grid_filter = grid_filter.clone();
            move |object| {
                let Some(info) = object.downcast_ref::<gio::FileInfo>() else {
                    return true;
                };
                if !entry_visible(&info.name(), show_hidden.get()) {
                    return false;
                }
                // The Rc is taken out of the cell before it is called: this runs
                // inside GTK's model machinery, and a filter that re-entered the
                // cell while it was borrowed would abort the process.
                let keep = grid_filter.borrow().clone();
                keep.is_none_or(|keep| keep(info))
            }
        });
        let filtered = gtk::FilterListModel::new(Some(dir_list.clone()), Some(filter));

        let sorter = gtk::CustomSorter::new({
            let rule = sort_rule.clone();
            move |a, b| compare_objects(a, b, rule.get())
        });
        let sorted = gtk::SortListModel::new(Some(filtered.clone()), Some(sorter));
        // Off, as in P1e-r1: each batch is sorted before the next lands, so the
        // grid's anchor can be an item position when `loading` goes false.
        sorted.set_incremental(false);

        let selection = gtk::MultiSelection::new(Some(sorted.clone()));
        let factory = gtk::SignalListItemFactory::new();
        let grid = gtk::GridView::builder()
            .model(&selection)
            .factory(&factory)
            .min_columns(1)
            .max_columns(1)
            .build();
        grid.add_css_class("gl-grid");

        let list = gtk::ColumnView::new(Some(selection.clone()));
        list.add_css_class("gl-list");
        list.set_enable_rubberband(true);
        list.set_reorderable(false);
        list.set_show_row_separators(false);
        list.set_show_column_separators(false);

        // Each presenter keeps its own scroller: a `GtkStack` is not
        // scrollable, and putting one inside a single scroller would stop the
        // grid and column view from being the scroller's scrollable child.
        // External horizontally: the list's minimum column width must never
        // become the window's minimum (CLAUDE.md's GTK lessons).
        let grid_scroller = gtk::ScrolledWindow::new();
        grid_scroller.set_child(Some(&grid));
        let list_scroller = gtk::ScrolledWindow::new();
        list_scroller.set_child(Some(&list));
        for scroller in [&grid_scroller, &list_scroller] {
            scroller.set_policy(gtk::PolicyType::External, gtk::PolicyType::Automatic);
            scroller.set_min_content_width(0);
            scroller.set_propagate_natural_width(false);
            scroller.set_propagate_natural_height(false);
            scroller.set_vexpand(true);
            scroller.set_hexpand(true);
        }

        let stack = gtk::Stack::new();
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);
        stack.add_named(&grid_scroller, Some("grid"));
        stack.add_named(&list_scroller, Some("list"));
        let mode = process.view_mode();
        stack.set_visible_child_name(mode.as_str());

        let scroller = grid_scroller;
        let body = gtk::Overlay::new();
        body.set_child(Some(&stack));
        let error = gtk::Label::new(None);
        error.add_css_class("gl-title");
        error.set_justify(gtk::Justification::Center);
        error.set_wrap(true);
        error.set_halign(gtk::Align::Center);
        error.set_valign(gtk::Align::Center);
        error.set_margin_start(scaled(GAP_L, scale));
        error.set_margin_end(scaled(GAP_L, scale));
        let error_back = gtk::Button::with_label("Back");
        error_back.set_halign(gtk::Align::Center);
        error_back.set_visible(false);
        let error_box = gtk::Box::new(gtk::Orientation::Vertical, scaled(GAP_M, scale));
        error_box.set_halign(gtk::Align::Center);
        error_box.set_valign(gtk::Align::Center);
        error_box.append(&error);
        error_box.append(&error_back);
        error_box.set_visible(false);
        body.add_overlay(&error_box);

        // The layer spans the viewport but never takes a press: the gesture is
        // on the viewport itself and cells keep their own controllers. The
        // rectangle is parented inside the layer for the view's whole life, so
        // no widget is reparented while a sequence is active.
        let rubber_layer = gtk::Fixed::new();
        rubber_layer.set_can_target(false);
        rubber_layer.set_hexpand(true);
        rubber_layer.set_vexpand(true);
        let rubber_rect = gtk::Box::new(gtk::Orientation::Vertical, 0);
        rubber_rect.add_css_class("gl-rubber-band");
        rubber_rect.set_can_target(false);
        rubber_rect.set_visible(false);
        rubber_layer.put(&rubber_rect, 0.0, 0.0);
        body.add_overlay(&rubber_layer);
        body.set_measure_overlay(&rubber_layer, false);
        body.set_clip_overlay(&rubber_layer, true);

        let banner = adw::Banner::new("Administrator: changes here affect the whole system.");
        banner.add_css_class("gl-admin-banner");
        banner.set_button_label(Some("Leave"));
        banner.set_revealed(false);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&banner);
        root.append(&body);

        let this = Rc::new(Self {
            root,
            body,
            banner,
            scroller,
            list_scroller,
            stack,
            grid,
            list,
            list_columns: RefCell::new(Vec::new()),
            list_cells: RefCell::new(Vec::new()),
            mode: Cell::new(mode),
            applying_selection: Cell::new(false),
            dir_list: RefCell::new(dir_list),
            dir_list_handlers: RefCell::new(Vec::new()),
            archive_store,
            archive: RefCell::new(None),
            archive_worker: RefCell::new(None),
            archive_poll: RefCell::new(None),
            archive_watch: RefCell::new(None),
            archive_gen: Cell::new(0),
            archive_change_gen: Cell::new(0),
            filtered,
            me: RefCell::new(Weak::new()),
            watch: RefCell::new(None),
            stall_names: RefCell::new(Vec::new()),
            stall_gen: Cell::new(0),
            sorted,
            selection,
            status,
            error,
            error_back,
            error_box,
            process: Rc::downgrade(process),
            window,
            tab,
            status_gate: status_gate.unwrap_or_else(|| Rc::new(Cell::new(true))),
            read_only: process.is_portal(),
            current: RefCell::new(None),
            sort_rule,
            show_hidden,
            grid_filter,
            started: Cell::new(Instant::now()),
            first_logged: Cell::new(false),
            loaded: Cell::new(false),
            wanted: RefCell::new(Vec::new()),
            selected: Cell::new(0),
            index: RefCell::new(HashMap::new()),
            counts: Cell::new((0, 0)),
            anchors: RefCell::new(HashMap::new()),
            pending_anchor: RefCell::new(None),
            scroll_top: Cell::new(true),
            scale: Rc::new(Cell::new(scale)),
            cell_positions: Rc::new(RefCell::new(Vec::new())),
            icon_watch: Cell::new(None),
            scroll_gen: Cell::new(0),
            settle_pending: Rc::new(Cell::new(false)),
            cap_pending: Rc::new(Cell::new(false)),
            context_on_item: Rc::new(Cell::new(false)),
            rubber_layer,
            rubber_rect,
            rubber: RefCell::new(None),
            cursor: RefCell::new(KeyboardFocus::default()),
            thumbnails: Rc::new(RefCell::new(Thumbnailer::new())),
            thumb_bindings: RefCell::new(HashMap::new()),
            list_thumb_bindings: RefCell::new(HashMap::new()),
            thumb_poll: RefCell::new(None),
            size_service: size::service(),
            cell_bindings: RefCell::new(HashMap::new()),
            size_hover: RefCell::new(None),
            size_hover_delay: RefCell::new(size::HoverDelay::default()),
            size_active: RefCell::new(None),
            size_poll: RefCell::new(None),
            size_gen: Cell::new(0),
            size_hover_gen: Cell::new(0),
        });

        *this.me.borrow_mut() = Rc::downgrade(&this);
        {
            let weak = Rc::downgrade(&this);
            this.error_back.connect_clicked(move |_| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let Some(process) = view.process.upgrade() else {
                    return;
                };
                if let Some(ui) = process.window(view.window) {
                    ui.dispatch(
                        fm_core::command::Caller::Ui,
                        fm_core::command::Invocation::new("nav.back", Vec::new()),
                    );
                }
            });
        }
        {
            let weak = Rc::downgrade(&this);
            let id = file_icon::connect_changed(move || {
                if let Some(view) = weak.upgrade() {
                    view.refresh_app_icons();
                }
            });
            this.icon_watch.set(Some(id));
        }
        // A hidden-files change reaches every live grid through the process,
        // so no window, tab or split tile needs walking the widget tree.
        process.register_folder_view(&this);
        this.wire_factory(&factory);
        this.wire_signals();
        this.build_list();
        this.wire_list_signals();
        this.set_view_mode(mode);
        if !this.read_only {
            this.attach_background_drop_target();
        }
        this.attach_rubber_band();
        {
            let weak = Rc::downgrade(&this);
            this.banner.connect_button_clicked(move |_| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let Some(process) = view.process.upgrade() else {
                    return;
                };
                if let Some(ui) = process.window(view.window) {
                    ui.dispatch(
                        fm_core::command::Caller::Ui,
                        fm_core::command::Invocation::new("tab.leave-admin", Vec::new()),
                    );
                }
            });
        }
        let weak = Rc::downgrade(&this);
        this.root.connect_destroy(move |_| {
            if let Some(view) = weak.upgrade() {
                view.cancel_size_all();
                view.stop_archive_worker();
                view.stop_archive_watch();
            }
        });
        this
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Whether the tab this view shows is an administrator tab. A split tile
    /// names its own tab; the single grid follows the focused tab.
    fn tab_admin(&self) -> bool {
        let Some(process) = self.process.upgrade() else {
            return false;
        };
        let Some(window) = process.window_snapshot(self.window) else {
            return false;
        };
        let id = self.tab.unwrap_or(window.focused_tab);
        window.tab(id).is_some_and(|tab| tab.admin)
    }

    /// Show the banner and the red tile border while the tab is an
    /// administrator tab, and remove both in place when it leaves.
    fn refresh_admin_scope(&self) {
        let admin = self.tab_admin();
        self.banner.set_revealed(admin);
        self.grid.set_tooltip_text(admin.then_some(
            "Dragging, recursive search and thumbnails are off in an administrator tab. Alt-click a file you don't own in the preview to edit it as administrator.",
        ));
        let mut parent = self.root.parent();
        while let Some(widget) = parent {
            if widget.has_css_class("gl-tile") {
                if admin {
                    widget.add_css_class("admin");
                } else {
                    widget.remove_css_class("admin");
                }
                break;
            }
            parent = widget.parent();
        }
    }

    fn wire_factory(self: &Rc<Self>, factory: &gtk::SignalListItemFactory) {
        {
            let weak = Rc::downgrade(self);
            let scale = self.scale.clone();
            factory.connect_setup(move |_, object| {
                let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let cell = make_cell(scale.get());
                item.set_child(Some(&cell));
                // The model is the selection's truth: GTK's own click
                // selection would run after the cell's gesture and undo a
                // Ctrl-click (Claude's P2i review). `select_item` from
                // `apply_selection` still works; activation still opens.
                item.set_selectable(false);
                let Some(view) = weak.upgrade() else {
                    return;
                };
                // GTK can move a bound item after an insertion without
                // emitting bind again. Keep its hit-test position current.
                let weak = Rc::downgrade(&view);
                item.connect_position_notify(move |item| {
                    if item.item().is_some()
                        && let Some(view) = weak.upgrade()
                        && let Some(cell) = item.child()
                    {
                        view.map_cell(&cell, item.position());
                    }
                });
                let click = gtk::GestureClick::new();
                click.set_button(1);
                let right_item = item.downgrade();
                let item = item.downgrade();
                let drag_item = item.clone();
                let weak = Rc::downgrade(&view);
                click.connect_released(move |gesture, _, _, _| {
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    let Some(item) = item.upgrade() else {
                        return;
                    };
                    let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
                        return;
                    };
                    let modifiers = gesture
                        .current_event()
                        .map(|event| event.modifier_state())
                        .unwrap_or(gdk::ModifierType::empty());
                    let name = info.name().into_os_string();
                    view.cursor.borrow_mut().set(name.clone());
                    view.grid.grab_focus();
                    view.click_item(name, modifiers);
                });
                cell.add_controller(click);

                let right = gtk::GestureClick::new();
                right.set_button(3);
                let weak = Rc::downgrade(&view);
                right.connect_pressed(move |gesture, _, _, _| {
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    if view.read_only {
                        return;
                    }
                    let Some(item) = right_item.upgrade() else {
                        return;
                    };
                    let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
                        return;
                    };
                    view.context_on_item.set(true);
                    // The scroller's own right press sees this flag in the
                    // same event, before this idle runs.
                    let flag = view.context_on_item.clone();
                    glib::idle_add_local_once(move || flag.set(false));
                    view.right_click_item(info.name().into_os_string(), gesture.widget());
                });
                cell.add_controller(right);
                // Query-tooltip identifies the bound item from the cell's
                // own binding, never from the pointer's position.
                let query_weak = Rc::downgrade(&view);
                cell.connect_query_tooltip(move |cell, _, _, keyboard, tooltip| {
                    let Some(view) = query_weak.upgrade() else {
                        return false;
                    };
                    let widget: gtk::Widget = cell.clone().upcast();
                    let Some(text) = view.query_tooltip_text(&widget, keyboard) else {
                        return false;
                    };
                    tooltip.set_text(Some(&text));
                    true
                });
                view.attach_size_motion(&cell);
                if !view.read_only {
                    view.setup_cell_drag_source(&cell, drag_item.clone());
                    view.setup_cell_drop_target(&cell, drag_item);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let scale = self.scale.clone();
            factory.connect_bind(move |_, object| {
                let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
                    return;
                };
                let Some(cell) = item.child().and_downcast::<gtk::Box>() else {
                    return;
                };
                cell.set_size_request(scaled(CELL_W, scale.get()), -1);
                // A recycled cell never keeps another item's temporary
                // rubber-band highlight.
                cell.remove_css_class("gl-rubber-hit");
                // A hidden item shows only while the setting admits it, and
                // always dimmed, so it cannot be mistaken for an ordinary
                // file. The `.gl-cell.hidden` rule lives in the look module.
                if is_hidden_name(&info.name()) {
                    cell.add_css_class("hidden");
                } else {
                    cell.remove_css_class("hidden");
                }
                if folder_archive::has_warning(&info) {
                    cell.add_css_class("warn");
                } else {
                    cell.remove_css_class("warn");
                }
                let details = details_for(&info);
                cell.set_has_tooltip(true);
                cell.update_property(&[gtk::accessible::Property::Description(&details)]);
                // Reset every recycled cell before its own binding is
                // validated. A thumbnail from A must never remain under B.
                if let Some(image) = cell.first_child().and_downcast::<gtk::Image>() {
                    show_type_icon(&image, &info);
                }
                if let Some(label) = cell.last_child().and_downcast::<gtk::Label>() {
                    label.set_text(&info.display_name());
                    label.update_property(&[
                        gtk::accessible::Property::Label(&info.display_name()),
                        gtk::accessible::Property::Description(&details),
                    ]);
                }
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let name = info.name().into_os_string();
                let widget: gtk::Widget = cell.clone().upcast();
                view.bind_size_cell(&widget, &info, &details);
                view.map_cell(&widget, item.position());
                view.update_label_mode(&widget, &name);
                view.request_thumbnail(&info, &widget, item, view.scale.get());
            });
        }
        {
            let positions = self.cell_positions.clone();
            let weak = Rc::downgrade(self);
            factory.connect_unbind(move |_, object| {
                let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let Some(cell) = item.child().and_downcast::<gtk::Box>() else {
                    return;
                };
                let widget: gtk::Widget = cell.clone().upcast();
                positions
                    .borrow_mut()
                    .retain(|(candidate, _)| candidate != &widget);
                cell.remove_css_class("gl-rubber-hit");
                cell.remove_css_class("hidden");
                cell.remove_css_class("warn");
                if let Some(view) = weak.upgrade() {
                    view.cancel_thumbnail_for(&widget);
                    view.unbind_size_cell(&widget);
                }
                if let Some(image) = cell.first_child().and_downcast::<gtk::Image>() {
                    image.set_paintable(None::<&gdk::Paintable>);
                }
                cell.set_has_tooltip(false);
            });
        }
    }

    /// Build the five list columns on the shared selection. The name column
    /// carries the icon and the row's drag and drop; every column's cell owns
    /// the same click and context gestures, so a press anywhere on the row
    /// reaches Gimbal's workspace selection.
    fn build_list(self: &Rc<Self>) {
        let columns: Vec<(SortBy, &str, bool)> = vec![
            (SortBy::Name, "Name", true),
            (SortBy::Size, "Size", false),
            (SortBy::Modified, "Modified", false),
            (SortBy::Type, "Type", false),
            (SortBy::Created, "Created", false),
        ];
        for (by, title, expand) in columns {
            let factory = gtk::SignalListItemFactory::new();
            {
                let weak = Rc::downgrade(self);
                let scale = self.scale.clone();
                factory.connect_setup(move |_, object| {
                    let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                        return;
                    };
                    let cell = make_list_cell(by, scale.get());
                    item.set_child(Some(&cell));
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    // A plain click is GTK's: the column view's row gesture
                    // updates the shared `MultiSelection`, which this view
                    // forwards to the workspace (see `wire_list_signals`).
                    let right = gtk::GestureClick::new();
                    right.set_button(3);
                    let right_item = item.downgrade();
                    let weak = Rc::downgrade(&view);
                    right.connect_pressed(move |gesture, _, _, _| {
                        let Some(view) = weak.upgrade() else {
                            return;
                        };
                        if view.read_only {
                            return;
                        }
                        let Some(item) = right_item.upgrade() else {
                            return;
                        };
                        let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
                            return;
                        };
                        view.context_on_item.set(true);
                        let flag = view.context_on_item.clone();
                        glib::idle_add_local_once(move || flag.set(false));
                        view.right_click_item(info.name().into_os_string(), gesture.widget());
                    });
                    cell.add_controller(right);
                    if !view.read_only {
                        view.setup_list_drag_source(&cell, item.downgrade());
                        view.setup_list_drop_target(&cell, item.downgrade());
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let scale = self.scale.clone();
                factory.connect_bind(move |_, object| {
                    let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                        return;
                    };
                    let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
                        return;
                    };
                    let Some(cell) = item.child().and_downcast::<gtk::Box>() else {
                        return;
                    };
                    if is_hidden_name(&info.name()) {
                        cell.add_css_class("hidden");
                    } else {
                        cell.remove_css_class("hidden");
                    }
                    if folder_archive::has_warning(&info) {
                        cell.add_css_class("warn");
                    } else {
                        cell.remove_css_class("warn");
                    }
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    view.bind_list_cell(&cell, by, &info, item, scale.get());
                });
            }
            {
                let weak = Rc::downgrade(self);
                factory.connect_unbind(move |_, object| {
                    let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                        return;
                    };
                    let Some(cell) = item.child().and_downcast::<gtk::Box>() else {
                        return;
                    };
                    cell.remove_css_class("hidden");
                    cell.remove_css_class("warn");
                    if let Some(view) = weak.upgrade() {
                        let widget: gtk::Widget = cell.clone().upcast();
                        view.list_cells
                            .borrow_mut()
                            .retain(|(candidate, _)| candidate != &widget);
                        if let Some(image) = cell.first_child().and_downcast::<gtk::Image>() {
                            view.cancel_list_thumbnail(&image);
                        }
                    }
                });
            }
            let column = gtk::ColumnViewColumn::new(Some(title), Some(factory.clone()));
            column.set_expand(expand);
            column.set_resizable(false);
            // A sorter is what makes GTK draw the header's sort arrow; it is
            // never attached to a model. Gimbal's own CustomSorter, driven by
            // the config, remains the one and only sort rule.
            let sorter = gtk::CustomSorter::new(|_, _| gtk::Ordering::Equal);
            column.set_sorter(Some(&sorter));
            self.list.append_column(&column);
            self.list_columns.borrow_mut().push((by, column));
        }
        self.wire_list_headers();
        self.sync_sort_indicator(self.sort_rule.get());
    }

    /// Attach a claiming gesture to each real column header. GTK's own header
    /// gesture would reorder its private sorter; claiming the press first lets
    /// the same click go through `view.set-sort`, so the Settings Sort rows
    /// and the column arrow always agree.
    fn wire_list_headers(self: &Rc<Self>) {
        let Some(header) = self.list.first_child() else {
            return;
        };
        let mut child = header.first_child();
        let mut index = 0;
        while let Some(title) = child {
            if let Some((by, _)) = self.list_columns.borrow().get(index).cloned() {
                let gesture = gtk::GestureClick::new();
                gesture.set_button(1);
                gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
                gesture.connect_pressed(move |gesture, _, _, _| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                });
                let weak = Rc::downgrade(self);
                gesture.connect_released(move |_, _, _, _| {
                    if let Some(view) = weak.upgrade() {
                        view.sort_from_header(by);
                    }
                });
                title.add_controller(gesture);
            }
            child = title.next_sibling();
            index += 1;
        }
    }

    /// The sort a header click asks for, dispatched through the same
    /// `view.set-sort` the Settings menu uses. A per-folder rule stays the
    /// scope; otherwise the global rule changes.
    fn sort_from_header(self: &Rc<Self>, by: SortBy) {
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        let Some(process) = self.process.upgrade() else {
            return;
        };
        let scope = {
            let config = process.config.borrow();
            if config.config().has_folder_sort(&folder) {
                "folder"
            } else {
                "global"
            }
        };
        // The view's rule is the one on screen; in the file chooser it is the
        // dialog's local sort, never the config's.
        let next = list::header_sort(self.sort_rule.get(), by);
        if let Some(tab) = self.tab {
            process.focus_tab(self.window, tab);
        }
        let arguments = vec![
            ("by".to_string(), next.by.as_str().to_string()),
            ("order".to_string(), next.order.as_str().to_string()),
            ("scope".to_string(), scope.to_string()),
        ];
        if let Some(ui) = process.window(self.window) {
            ui.dispatch(
                fm_core::command::Caller::Ui,
                fm_core::command::Invocation::new("view.set-sort", arguments),
            );
        } else {
            process.dispatch_for_window(
                self.window,
                fm_core::command::Caller::Ui,
                fm_core::command::Invocation::new("view.set-sort", arguments),
            );
        }
        // A headless or still-being-built window has no `sort_changed` pass;
        // apply the same rule here. The app's refresh sees it equal and stops.
        self.set_sort(next);
    }

    /// Keep GTK's header arrow on the config's sorted column. The arrow is
    /// presentation only: the shared `CustomSorter` has already been changed.
    fn sync_sort_indicator(&self, rule: SortRule) {
        let direction = match rule.order {
            SortOrder::Ascending => gtk::SortType::Ascending,
            SortOrder::Descending => gtk::SortType::Descending,
        };
        if let Some((_, column)) = self
            .list_columns
            .borrow()
            .iter()
            .find(|(by, _)| *by == rule.by)
        {
            self.list.sort_by_column(Some(column), direction);
        }
        // `GtkColumnViewSorter`'s set_column only notifies the new primary
        // column (gtkcolumnviewsorter.c:399), so the old title kept its arrow.
        // Repaint every title's indicator from the config rule.
        let Some(header) = self.list.first_child() else {
            return;
        };
        let columns = self.list_columns.borrow();
        for (index, (by, _)) in columns.iter().enumerate() {
            let Some(title) = nth_header_title(&header, index) else {
                continue;
            };
            let Some(icon) = title.first_child().and_then(|box_| box_.last_child()) else {
                continue;
            };
            for class in ["ascending", "descending", "unsorted"] {
                icon.remove_css_class(class);
            }
            icon.set_visible(true);
            if *by == rule.by {
                icon.add_css_class(match rule.order {
                    SortOrder::Ascending => "ascending",
                    SortOrder::Descending => "descending",
                });
            } else {
                icon.add_css_class("unsorted");
            }
        }
    }

    fn bind_list_cell(
        self: &Rc<Self>,
        cell: &gtk::Box,
        by: SortBy,
        info: &gio::FileInfo,
        item: &gtk::ListItem,
        scale: f64,
    ) {
        let widget: gtk::Widget = cell.clone().upcast();
        let mut cells = self.list_cells.borrow_mut();
        if let Some((_, position)) = cells.iter_mut().find(|(candidate, _)| *candidate == widget) {
            *position = item.position();
        } else {
            cells.push((widget.clone(), item.position()));
        }
        drop(cells);
        let details = details_for(info);
        cell.set_has_tooltip(true);
        cell.update_property(&[gtk::accessible::Property::Description(&details)]);
        match by {
            SortBy::Name => {
                if let Some(image) = cell.first_child().and_downcast::<gtk::Image>() {
                    show_type_icon(&image, info);
                    self.request_list_thumbnail(info, &image, item, scale);
                }
                if let Some(label) = cell.last_child().and_downcast::<gtk::Label>() {
                    label.set_text(&info.display_name());
                    label.update_property(&[
                        gtk::accessible::Property::Label(&info.display_name()),
                        gtk::accessible::Property::Description(&details),
                    ]);
                }
            }
            SortBy::Size => {
                let text = list::size_text(
                    info.file_type() == gio::FileType::Directory,
                    folder_cached_bytes(self, info),
                    info.size(),
                );
                set_list_text(cell, &text);
            }
            SortBy::Modified => {
                let seconds = info.modification_date_time().map(|date| date.to_unix());
                set_list_text(cell, &list::date_text(seconds));
            }
            SortBy::Type => {
                set_list_text(
                    cell,
                    &list::type_text(
                        info.file_type() == gio::FileType::Directory,
                        info.content_type().as_deref(),
                    ),
                );
            }
            SortBy::Created => {
                set_list_text(cell, &list::date_text(created_seconds(info)));
            }
        }
    }

    fn wire_list_signals(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.list.connect_activate(move |_, position| {
                if let Some(view) = weak.upgrade() {
                    view.open_position(position);
                }
            });
        }
        {
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            key.connect_key_pressed(move |_, key, _, modifiers| {
                let Some(view) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                view.key_pressed(key, modifiers)
            });
            self.list.add_controller(key);
        }
        {
            // GTK's rubber band edits the shared MultiSelection directly. Feed
            // its final set to the workspace just as the grid's own band does.
            let weak = Rc::downgrade(self);
            self.selection
                .connect_selection_changed(move |model, changed, _| {
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    if view.applying_selection.get() || !view.list_mode() {
                        return;
                    }
                    let mut names: Vec<OsString> = (0..model.n_items())
                        .filter(|position| model.is_selected(*position))
                        .filter_map(|position| {
                            model
                                .item(position)
                                .and_downcast::<gio::FileInfo>()
                                .map(|info| info.name().into_os_string())
                        })
                        .collect();
                    {
                        let wanted = view.wanted.borrow();
                        if names.len() == wanted.len()
                            && names.iter().all(|name| wanted.contains(name))
                        {
                            return;
                        }
                    }
                    let Some(tab) = view.source_tab() else {
                        return;
                    };
                    // The workspace records its focused name, and the status
                    // and preview read it: keep the model's changed item first.
                    let changed = model
                        .item(changed)
                        .and_downcast::<gio::FileInfo>()
                        .map(|info| info.name().into_os_string());
                    if let Some(changed) = changed
                        && let Some(index) = names.iter().position(|name| *name == changed)
                    {
                        let name = names.remove(index);
                        names.insert(0, name);
                    }
                    if let Some(name) = names.first() {
                        view.cursor.borrow_mut().set(name.clone());
                    }
                    if let Some(process) = view.process.upgrade() {
                        process.selection_drag_tab(view.window, tab, &names, false, false);
                    }
                });
        }
    }

    pub fn list_mode(&self) -> bool {
        self.mode.get() == ViewMode::List
    }

    /// The scroller whose scrollable child is on screen.
    fn presenter_scroller(&self) -> &gtk::ScrolledWindow {
        if self.list_mode() {
            &self.list_scroller
        } else {
            &self.scroller
        }
    }

    /// Switch which widget presents the shared models. The setting is one per
    /// app, so `Process::apply_view_mode` calls this on every live view.
    pub fn set_view_mode(&self, mode: ViewMode) {
        let anchor = self.first_visible_name();
        self.mode.set(mode);
        self.stack.set_visible_child_name(mode.as_str());
        self.sync_sort_indicator(self.sort_rule.get());
        if let Some(name) = anchor
            && let Some(position) = self.position_of_name(&name)
        {
            self.scroll_to_item(position);
        }
        crate::log!(
            "folder",
            "view mode is now {} for {}",
            mode.as_str(),
            self.current
                .borrow()
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        );
    }

    fn setup_list_drag_source(
        self: &Rc<Self>,
        cell: &gtk::Box,
        item: glib::WeakRef<gtk::ListItem>,
    ) {
        let source = gtk::DragSource::new();
        source.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
        let weak = Rc::downgrade(self);
        let scale = self.scale.clone();
        let icon_widget: Rc<RefCell<Option<gtk::Widget>>> = Rc::new(RefCell::new(None));
        {
            let icon_widget = icon_widget.clone();
            let scale = scale.clone();
            let actions = source.clone();
            source.connect_prepare(move |_, _, _| {
                dnd::prepare_drag();
                icon_widget.borrow_mut().take();
                let view = weak.upgrade()?;
                if view.tab_admin() {
                    return None;
                }
                let item = item.upgrade()?;
                let info = item.item().and_downcast::<gio::FileInfo>()?;
                let items = view.drag_items(info.name().into_os_string());
                if items.is_empty() {
                    return None;
                }
                let first = items
                    .first()
                    .and_then(|item| item.path.file_name())
                    .map(std::ffi::OsString::from);
                let drag_info = first.and_then(|name| view.info_for_name(&name));
                let icon =
                    drag_info
                        .as_ref()
                        .and_then(|info| match file_icon::for_file_info(info) {
                            FileIcon::Folder => info.icon(),
                            FileIcon::App(icon) => Some(icon),
                            FileIcon::Placeholder => None,
                        });
                let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
                dnd::set_internal_drag(items.clone());
                let widget = dnd::drag_icon(icon.as_ref(), items.len(), scale.get());
                *icon_widget.borrow_mut() = Some(widget);
                let content = if view.archive.borrow().is_some() {
                    actions.set_actions(gdk::DragAction::COPY);
                    view.archive_export_content(&paths)
                } else {
                    actions.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
                    dnd::content_for(&paths)
                };
                if content.is_none() {
                    icon_widget.borrow_mut().take();
                }
                content
            });
        }
        {
            let icon_widget = icon_widget.clone();
            source.connect_drag_begin(move |_, drag| {
                let Some(widget) = icon_widget.borrow().clone() else {
                    return;
                };
                let drag_icon = gtk::DragIcon::for_drag(drag);
                drag_icon.set_child(Some(&widget));
                let hot = scaled(ICON_GRID, scale.get()) / 2;
                drag.set_hotspot(hot, hot);
            });
        }
        let weak_end = Rc::downgrade(self);
        let end_icon = icon_widget.clone();
        source.connect_drag_end(move |_, drag, _| {
            dnd::clear_internal_drag();
            end_icon.borrow_mut().take();
            gtk::DragIcon::for_drag(drag).set_child(None::<&gtk::Widget>);
            if let Some(view) = weak_end.upgrade()
                && let Some(process) = view.process.upgrade()
            {
                process.drag_finished(view.window);
            }
        });
        let weak_cancel = Rc::downgrade(self);
        let cancel_icon = icon_widget;
        source.connect_drag_cancel(move |_, drag, _| {
            dnd::clear_internal_drag();
            cancel_icon.borrow_mut().take();
            gtk::DragIcon::for_drag(drag).set_child(None::<&gtk::Widget>);
            if let Some(view) = weak_cancel.upgrade()
                && let Some(process) = view.process.upgrade()
            {
                process.drag_finished(view.window);
            }
            false
        });
        cell.add_controller(source);
    }

    fn setup_list_drop_target(
        self: &Rc<Self>,
        cell: &gtk::Box,
        item: glib::WeakRef<gtk::ListItem>,
    ) {
        let weak = Rc::downgrade(self);
        let folder: Rc<dyn Fn() -> Option<PathBuf>> = Rc::new(move || {
            let view = weak.upgrade()?;
            if view.tab_admin() {
                return None;
            }
            let item = item.upgrade()?;
            let info = item.item().and_downcast::<gio::FileInfo>()?;
            if info.file_type() != gio::FileType::Directory {
                return None;
            }
            let folder = view.current.borrow().clone()?;
            Some(folder.join(info.name()))
        });
        dnd::attach_folder_target(
            cell,
            self.process.clone(),
            self.window,
            folder,
            Some("only folders are drop targets"),
            None,
        );
    }

    fn request_list_thumbnail(
        self: &Rc<Self>,
        info: &gio::FileInfo,
        image: &gtk::Image,
        item: &gtk::ListItem,
        scale: f64,
    ) {
        self.cancel_list_thumbnail(image);
        if self.tab_admin() || self.archive.borrow().is_some() {
            return;
        }
        let Some(kind) = thumb_kind(info) else {
            return;
        };
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        let path = folder.join(info.name());
        let revision = revision_from_info(info);
        let device = f64::from(image.scale_factor().max(1));
        let edge = (f64::from(scaled(ICON_ROW, scale)) * device)
            .round()
            .max(32.0) as i32;
        let target = core_preview::render_plan(edge, edge, 1.0).size;
        let key = ThumbKey {
            path: path.clone(),
            revision: revision.clone(),
            width: target.width,
            height: target.height,
            kind,
        };
        if let Some(texture) = thumbs::cached(&key) {
            image.set_paintable(Some(&texture));
            return;
        }
        let candidates = if kind == ThumbKind::Video {
            core_preview::thumbnail_candidates_unchecked(info)
        } else {
            Vec::new()
        };
        if kind == ThumbKind::Video && candidates.is_empty() {
            return;
        }
        let token = {
            let mut thumbnailer = self.thumbnails.borrow_mut();
            thumbnailer.request(key, path, candidates)
        };
        let Ok((token, _scheduled)) = token else {
            return;
        };
        self.list_thumb_bindings.borrow_mut().insert(
            token,
            ListThumbBinding {
                image: image.downgrade(),
                item: item.downgrade(),
                name: info.name().into_os_string(),
                revision,
            },
        );
        self.ensure_thumb_poll();
    }

    fn cancel_list_thumbnail(&self, image: &gtk::Image) {
        let mut remove = Vec::new();
        for (token, binding) in self.list_thumb_bindings.borrow().iter() {
            if binding
                .image
                .upgrade()
                .is_some_and(|candidate| candidate == *image)
            {
                remove.push(*token);
            }
        }
        for token in remove {
            self.thumbnails.borrow().cancel(token);
            self.list_thumb_bindings.borrow_mut().remove(&token);
        }
    }

    fn wire_signals(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.grid.connect_activate(move |_, position| {
                if let Some(view) = weak.upgrade() {
                    view.open_position(position);
                }
            });
        }
        {
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            key.connect_key_pressed(move |_, key, _, modifiers| {
                let Some(view) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                view.key_pressed(key, modifiers)
            });
            self.grid.add_controller(key);
        }
        {
            let weak = Rc::downgrade(self);
            self.scroller
                .hadjustment()
                .connect_notify_local(Some("page-size"), move |_, _| {
                    if let Some(view) = weak.upgrade() {
                        view.schedule_cap();
                    }
                });
        }
        {
            // GTK 4.22 has no built-in key that opens a tooltip. If a
            // keyboard/assistive query does reach the focused grid, resolve it
            // through the focused cell's binding and start the same states.
            let weak = Rc::downgrade(self);
            self.grid
                .connect_query_tooltip(move |_, _, _, keyboard, tooltip| {
                    if !keyboard {
                        return false;
                    }
                    let Some(view) = weak.upgrade() else {
                        return false;
                    };
                    let Some(text) = view.focused_tooltip_text() else {
                        return false;
                    };
                    tooltip.set_text(Some(&text));
                    true
                });
        }
        {
            // A keyboard/assistive tooltip demand belongs to the focused grid;
            // moving focus away dismisses/cancels it without a pointer.
            let focus = gtk::EventControllerFocus::new();
            let weak = Rc::downgrade(self);
            focus.connect_leave(move |_| {
                if let Some(view) = weak.upgrade() {
                    let keyboard = view
                        .size_active
                        .borrow()
                        .as_ref()
                        .is_some_and(|active| active.keyboard);
                    if keyboard {
                        view.cancel_size_active();
                    }
                }
            });
            self.grid.add_controller(focus);
        }
        for scroller in [self.scroller.clone(), self.list_scroller.clone()] {
            let right = gtk::GestureClick::new();
            right.set_button(3);
            let weak = Rc::downgrade(self);
            right.connect_pressed(move |gesture, _, x, y| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if view.read_only || view.context_on_item.replace(false) {
                    return;
                }
                let Some(folder) = view.current.borrow().clone() else {
                    return;
                };
                view.background_click(folder, gesture.widget(), (x, y));
            });
            scroller.add_controller(right);

            let weak = Rc::downgrade(self);
            scroller.vadjustment().connect_value_changed(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.schedule_anchor();
                }
            });
        }
        let list = self.dir_list.borrow().clone();
        self.connect_dir_list(&list);
    }

    /// Wire one `DirectoryList`'s signals to this view, remembering the
    /// handler ids so a replaced list can be disconnected.
    fn connect_dir_list(self: &Rc<Self>, list: &gtk::DirectoryList) {
        let mut handlers = Vec::new();
        {
            let weak = Rc::downgrade(self);
            handlers.push(list.connect_items_changed(move |list, _, _, added| {
                if let Some(view) = weak.upgrade() {
                    if added > 0 && !view.first_logged.replace(true) {
                        crate::log!(
                            "folder",
                            "first items in model: +{added} ({} so far) in {} ms",
                            list.n_items(),
                            view.started.get().elapsed().as_millis()
                        );
                    }
                    view.schedule_settle();
                }
            }));
        }
        {
            let weak = Rc::downgrade(self);
            handlers.push(list.connect_loading_notify(move |list| {
                if list.is_loading() {
                    return;
                }
                if let Some(view) = weak.upgrade()
                    && view.archive.borrow().is_none()
                {
                    view.finished();
                }
            }));
        }
        {
            let weak = Rc::downgrade(self);
            handlers.push(list.connect_error_notify(move |list| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if view.archive.borrow().is_some() {
                    return;
                }
                match list.error() {
                    Some(error) => view.show_error(&error.to_string()),
                    None => view.hide_error(),
                }
            }));
        }
        *self.dir_list_handlers.borrow_mut() = handlers;
    }

    /// Swap in a fresh `DirectoryList` with the same attributes. GTK clears a
    /// list's queued monitor events only in `dispose`
    /// (gtk-4.22.4:gtk/gtkdirectorylist.c:255-272), so `set_file` on the same
    /// list cannot undo a stalled queue. The caller sets the folder again.
    fn fresh_dir_list(&self) {
        let Some(me) = self.me.borrow().upgrade() else {
            return;
        };
        let old = self.dir_list.borrow().clone();
        for id in self.dir_list_handlers.borrow_mut().drain(..) {
            old.disconnect(id);
        }
        old.set_file(None::<&gio::File>);
        let attributes = old.attributes();
        let list = gtk::DirectoryList::new(attributes.as_deref(), None::<&gio::File>);
        me.connect_dir_list(&list);
        *self.dir_list.borrow_mut() = list.clone();
        self.filtered.set_model(Some(&list));
    }

    /// Watch the shown folder ourselves, to notice when GtkDirectoryList stops
    /// applying changes. GTK 4.22 queues each monitor event and handles them
    /// in order; a "created" event whose file is gone before GTK's query
    /// returns (a browser's `.part` file) is never handled, and every later
    /// event waits behind it forever
    /// (gtk-4.22.4:gtk/gtkdirectorylist.c `handle_event`: `if (!info) return
    /// FALSE`). A rename or move then left the old row in the grid (Kyle,
    /// Nov 8, in `~/Downloads`). Administrator views are skipped: they are
    /// re-read after every administrator job, and root-only paths can't be
    /// checked from here.
    fn watch_folder(&self, folder: &Path, scope: fm_core::admin::Scope) {
        self.stop_watching();
        if scope == fm_core::admin::Scope::Admin {
            return;
        }
        let Ok(monitor) = gio::File::for_path(folder)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        else {
            return;
        };
        let weak = self.me.borrow().clone();
        monitor.connect_changed(move |_, file, other, event| {
            if let Some(view) = weak.upgrade() {
                view.note_change(file, other, event);
            }
        });
        *self.watch.borrow_mut() = Some(monitor);
    }

    fn stop_watching(&self) {
        self.stall_gen.set(self.stall_gen.get() + 1);
        self.stall_names.borrow_mut().clear();
        if let Some(monitor) = self.watch.borrow_mut().take() {
            monitor.cancel();
        }
    }

    fn note_change(
        &self,
        file: &gio::File,
        other: Option<&gio::File>,
        event: gio::FileMonitorEvent,
    ) {
        use gio::FileMonitorEvent as Event;
        let files: Vec<&gio::File> = match event {
            Event::Created | Event::MovedIn | Event::Deleted | Event::MovedOut => vec![file],
            Event::Renamed => std::iter::once(file).chain(other).collect(),
            _ => return,
        };
        {
            let mut names = self.stall_names.borrow_mut();
            for file in files {
                if let Some(name) = file.basename() {
                    names.push(name.into_os_string());
                }
            }
        }
        self.schedule_stall_check(STALL_FIRST, false);
    }

    /// Compare GTK's listing with the disk for the names that changed. A first
    /// disagreement may just be GTK's query still running, so check once more;
    /// a second one means the list has stalled, and it is replaced.
    fn schedule_stall_check(&self, delay: Duration, second: bool) {
        let generation = self.stall_gen.get() + 1;
        self.stall_gen.set(generation);
        let weak = self.me.borrow().clone();
        glib::timeout_add_local_once(delay, move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if view.stall_gen.get() != generation {
                return;
            }
            let Some(folder) = view.current.borrow().clone() else {
                return;
            };
            let list = view.dir_list.borrow().clone();
            if list.is_loading() {
                view.schedule_stall_check(STALL_FIRST, second);
                return;
            }
            let listed: std::collections::HashSet<OsString> = (0..list.n_items())
                .filter_map(|position| list.item(position).and_downcast::<gio::FileInfo>())
                .map(|info| info.name().into_os_string())
                .collect();
            let names = view.stall_names.borrow().clone();
            let checks: Vec<(bool, bool)> = names
                .iter()
                .map(|name| {
                    (
                        listed.contains(name),
                        std::fs::symlink_metadata(folder.join(name)).is_ok(),
                    )
                })
                .collect();
            if !listing_disagrees(&checks) {
                view.stall_names.borrow_mut().clear();
                return;
            }
            if !second {
                view.schedule_stall_check(STALL_SECOND, true);
                return;
            }
            crate::log!(
                "folder",
                "GTK's listing of {} stopped following changes ({} name(s) disagree with the disk); re-reading",
                folder.display(),
                checks
                    .iter()
                    .filter(|(listed, on_disk)| listed != on_disk)
                    .count()
            );
            view.reload();
        });
    }

    /// Show one folder. `restore` is true for a tab switch, a restore or a
    /// back/forward; `anchor` is the model's recorded name when it has one.
    pub fn set_folder(
        &self,
        folder: &Path,
        rule: SortRule,
        anchor: Option<OsString>,
        restore: bool,
        folder_memory: bool,
    ) {
        self.cancel_rubber();
        let folder = folder.to_path_buf();
        // `split_path` says the first regular file on the way is the archive,
        // even if it is damaged. Keep that answer for a tab already inside an
        // archive whose file was deleted while open, so the view can show A1's
        // error instead of GIO's "not a folder".
        let split = fm_core::archive::split_path(&folder).or_else(|| {
            let archive = self.archive.borrow();
            let current = archive.as_ref()?;
            folder
                .strip_prefix(&current.archive)
                .ok()
                .map(|inner| (current.archive.clone(), inner.to_path_buf()))
        });
        // The per-folder memory is for back/forward only, where the model has
        // cleared the tab's anchor. A tab switch uses the tab's own anchor or
        // the top: another tab's place in the same folder must not leak in
        // (Claude's P2i review).
        let stored = restore
            .then(|| {
                anchor.clone().or_else(|| {
                    folder_memory
                        .then(|| self.anchors.borrow().get(&folder).cloned())
                        .flatten()
                })
            })
            .flatten();
        *self.current.borrow_mut() = Some(folder.clone());
        self.cancel_all_thumbnails();
        self.cancel_size_all();
        self.cell_bindings.borrow_mut().clear();
        self.cell_positions.borrow_mut().clear();
        self.list_cells.borrow_mut().clear();
        self.cursor.borrow_mut().reset();
        self.sort_rule.set(rule);
        self.sync_sort_indicator(rule);
        self.started.set(Instant::now());
        self.first_logged.set(false);
        self.loaded.set(false);
        self.wanted.borrow_mut().clear();
        self.selected.set(0);
        self.counts.set((0, 0));
        self.update_status();
        self.hide_error();
        *self.pending_anchor.borrow_mut() = stored.clone();
        self.scroll_top.set(!restore || stored.is_none());
        self.invalidate_scroll();

        let attributes = sort::attributes(rule);
        let list = self.dir_list.borrow().clone();
        if list.attributes().as_deref() != Some(attributes.as_str()) {
            list.set_attributes(Some(attributes.as_str()));
        }
        if let Some(sorter) = self.sorted.sorter().and_downcast::<gtk::CustomSorter>() {
            sorter.changed(gtk::SorterChange::Different);
        }
        self.refresh_admin_scope();
        let scope = if self.tab_admin() {
            fm_core::admin::Scope::Admin
        } else {
            fm_core::admin::Scope::User
        };
        if let Some((archive, inner)) = split {
            self.show_archive(&folder, archive, inner);
            return;
        }
        self.show_plain_folder(&folder, scope);
    }

    /// Leave archive mode and hand the shared filter chain back to the real
    /// `DirectoryList`.
    fn show_plain_folder(&self, folder: &Path, scope: fm_core::admin::Scope) {
        self.stop_archive_worker();
        self.stop_archive_watch();
        self.archive_store.remove_all();
        *self.archive.borrow_mut() = None;
        let list = self.dir_list.borrow().clone();
        self.filtered.set_model(Some(&list));
        crate::log!(
            "folder",
            "listing {} ({} scope, sort {} {}, folders first {})",
            folder.display(),
            scope.as_str(),
            self.sort_rule.get().by.as_str(),
            self.sort_rule.get().order.as_str(),
            self.sort_rule.get().folders_first
        );
        list.set_file(Some(&fm_core::admin::gfile(folder, scope)));
        self.watch_folder(folder, scope);
    }

    /// List one folder inside an archive from the process's cached index, or
    /// start A1's `list` on a worker when the cache has no current entry.
    fn show_archive(&self, folder: &Path, archive: PathBuf, inner: PathBuf) {
        self.stop_watching();
        self.stop_archive_worker();
        *self.archive.borrow_mut() = Some(ArchiveView {
            archive: archive.clone(),
            inner: inner.clone(),
            index: None,
        });
        let list = self.dir_list.borrow().clone();
        list.set_file(None::<&gio::File>);
        let store = self.archive_store.clone();
        store.remove_all();
        self.filtered.set_model(Some(&store));
        crate::log!(
            "folder",
            "listing {} inside {} (sort {} {}, folders first {})",
            inner.display(),
            archive.display(),
            self.sort_rule.get().by.as_str(),
            self.sort_rule.get().order.as_str(),
            self.sort_rule.get().folders_first
        );
        let _ = folder;
        self.watch_archive(&archive);
        self.start_archive_load(&archive);
    }

    fn start_archive_load(&self, archive: &Path) {
        self.stop_archive_worker();
        let Some(key) = folder_archive::CacheKey::for_path(archive) else {
            self.show_error("This archive is no longer available.");
            return;
        };
        if let Some(process) = self.process.upgrade()
            && let Some(index) = process.archive_cache().get(&key)
        {
            self.apply_archive_index(key, Ok(index));
            return;
        }
        let generation = self.archive_gen.get() + 1;
        self.archive_gen.set(generation);
        self.show_loading();
        let (sender, receiver) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let path = archive.to_path_buf();
        let thread_key = key.clone();
        let password = self
            .process
            .upgrade()
            .and_then(|process| process.archive_password(archive));
        let spawned = std::thread::Builder::new()
            .name("gimbal-archive-list".to_string())
            .spawn(move || {
                let limits = fm_core::archive::ArchiveLimits::default();
                let options = password.as_ref().map_or_else(
                    || ReadOptions::new(limits),
                    |password| ReadOptions::with_password(limits, password),
                );
                let result =
                    fm_core::archive::list(&path, &options, &|| flag.load(Ordering::Relaxed))
                        .map(Arc::new)
                        .map_err(|error| match error {
                            fm_core::archive::ArchiveError::PasswordNeeded { .. } => {
                                ArchiveLoadError::Password { wrong: false }
                            }
                            fm_core::archive::ArchiveError::WrongPassword { .. } => {
                                ArchiveLoadError::Password { wrong: true }
                            }
                            other => ArchiveLoadError::Other(other.to_string()),
                        });
                let _ = sender.send((generation, thread_key, result));
            });
        if let Err(error) = spawned {
            self.show_error(&format!("Could not start reading the archive: {error}"));
            return;
        }
        *self.archive_worker.borrow_mut() = Some(ArchiveWorker {
            generation,
            key,
            cancel,
            receiver,
        });
        self.ensure_archive_poll();
    }

    fn stop_archive_worker(&self) {
        if let Some(worker) = self.archive_worker.borrow_mut().take() {
            worker.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn ensure_archive_poll(&self) {
        if self.archive_poll.borrow().is_some() {
            return;
        }
        let weak = self.me.borrow().clone();
        let source = glib::timeout_add_local(Duration::from_millis(ARCHIVE_POLL_MS), move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            view.poll_archive_once()
        });
        *self.archive_poll.borrow_mut() = Some(source);
    }

    fn poll_archive_once(&self) -> glib::ControlFlow {
        let received = {
            let worker = self.archive_worker.borrow();
            let Some(worker) = worker.as_ref() else {
                *self.archive_poll.borrow_mut() = None;
                return glib::ControlFlow::Break;
            };
            match worker.receiver.try_recv() {
                Ok(value) => Some(value),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some((
                    worker.generation,
                    worker.key.clone(),
                    Err(ArchiveLoadError::Other(
                        "the archive reading thread stopped".to_string(),
                    )),
                )),
            }
        };
        let Some((generation, key, result)) = received else {
            return glib::ControlFlow::Continue;
        };
        let current = self.archive_worker.borrow_mut().take();
        if current
            .as_ref()
            .is_some_and(|worker| worker.generation != generation)
        {
            return glib::ControlFlow::Continue;
        }
        if generation == self.archive_gen.get() {
            self.apply_archive_index(key, result);
        }
        if self.archive_worker.borrow().is_none() {
            *self.archive_poll.borrow_mut() = None;
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    }

    fn apply_archive_index(
        &self,
        key: folder_archive::CacheKey,
        result: Result<Arc<ArchiveIndex>, ArchiveLoadError>,
    ) {
        match result {
            Ok(index) => {
                if let Some(process) = self.process.upgrade() {
                    process.archive_cache().insert(key.clone(), index.clone());
                }
                let Some((archive, inner)) = self
                    .archive
                    .borrow()
                    .as_ref()
                    .map(|view| (view.archive.clone(), view.inner.clone()))
                else {
                    return;
                };
                if key.path != archive {
                    return;
                }
                // A folder the fresh index no longer has sends the tab to the
                // archive's root, where it can still be browsed.
                if !inner.as_os_str().is_empty() && index.entry(&inner).is_none() {
                    crate::log!(
                        "archive",
                        "{} no longer exists in {}; opening the archive root",
                        inner.display(),
                        archive.display()
                    );
                    self.archive_store.remove_all();
                    if let Some(process) = self.process.upgrade() {
                        process.nav_go_path(self.window, archive);
                    }
                    return;
                }
                let store = self.archive_store.clone();
                store.remove_all();
                for entry in index.children(&inner) {
                    store.append(&folder_archive::info_for_entry(entry));
                }
                if let Some(view) = self.archive.borrow_mut().as_mut() {
                    view.index = Some(index);
                }
                self.hide_error();
                self.loaded.set(true);
                crate::log!(
                    "archive",
                    "listing complete: {} items in {} ms for {}",
                    self.selection.n_items(),
                    self.started.get().elapsed().as_millis(),
                    key.path.display()
                );
                self.rebuild_index();
                self.apply_selection();
                self.count_listed();
                self.update_status();
                self.restore_scroll();
            }
            Err(ArchiveLoadError::Other(message)) => self.show_error(&message),
            Err(ArchiveLoadError::Password { wrong }) => {
                let Some(process) = self.process.upgrade() else {
                    return;
                };
                let archive = key.path.clone();
                let archive_done = archive.clone();
                if wrong {
                    process.forget_archive_password(&archive);
                }
                let weak = self.me.borrow().clone();
                let window = self.window;
                let done = process.clone();
                process.prompt_archive_password(
                    window,
                    &archive,
                    wrong,
                    Rc::new(move |password| match password {
                        Some(password) => {
                            done.remember_archive_password(&archive_done, password);
                            if let Some(view) = weak.upgrade() {
                                view.start_archive_load(&archive_done);
                            }
                        }
                        None => {
                            // Back where the user was: the folder that holds
                            // the archive, not a second prompt.
                            let parent = archive_done
                                .parent()
                                .map(Path::to_path_buf)
                                .unwrap_or_else(|| PathBuf::from("/"));
                            done.nav_go_path(window, parent);
                        }
                    }),
                );
            }
        }
    }

    fn show_loading(&self) {
        self.error.set_text("Opening archive…");
        self.error_back.set_visible(false);
        self.error_box.set_visible(true);
    }

    fn hide_error(&self) {
        self.error_box.set_visible(false);
        self.error_back.set_visible(false);
    }

    fn watch_archive(&self, archive: &Path) {
        if self
            .archive_watch
            .borrow()
            .as_ref()
            .is_some_and(|(shown, _)| shown == archive)
        {
            return;
        }
        self.stop_archive_watch();
        let Ok(monitor) = gio::File::for_path(archive)
            .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        else {
            return;
        };
        let weak = self.me.borrow().clone();
        let path = archive.to_path_buf();
        let watched = path.clone();
        monitor.connect_changed(move |_, _, _, _| {
            if let Some(view) = weak.upgrade() {
                view.archive_changed(watched.clone());
            }
        });
        *self.archive_watch.borrow_mut() = Some((path, monitor));
    }

    fn stop_archive_watch(&self) {
        if let Some((_, monitor)) = self.archive_watch.borrow_mut().take() {
            monitor.cancel();
        }
    }

    /// The archive changed on disk. Debounce a burst of writes, then forget
    /// the cached index and re-read the folder the tab shows.
    fn archive_changed(&self, archive: PathBuf) {
        let generation = self.archive_change_gen.get() + 1;
        self.archive_change_gen.set(generation);
        let weak = self.me.borrow().clone();
        crate::log!(
            "archive",
            "{} changed on disk; re-reading the open tabs",
            archive.display()
        );
        glib::timeout_add_local_once(Duration::from_millis(ARCHIVE_CHANGE_MS), move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if view.archive_change_gen.get() != generation {
                return;
            }
            view.reload_archive(&archive);
        });
    }

    fn reload_archive(&self, archive: &Path) {
        if self
            .archive
            .borrow()
            .as_ref()
            .is_none_or(|view| view.archive != archive)
        {
            return;
        }
        if !archive.exists() {
            self.show_error("This archive is no longer available.");
            return;
        }
        if let Some(process) = self.process.upgrade() {
            process.archive_cache().remove_path(archive);
        }
        self.start_archive_load(archive);
    }

    /// Drop this view's folder monitor, thumbnail demand and folder-size walk
    /// when its folder is under a mount that is about to be unmounted. The
    /// relocation or a terminal-failure refresh gives it a new folder.
    pub fn release_root(&self, root: &Path) -> bool {
        self.cancel_rubber();
        let Some(current) = self.current.borrow().clone() else {
            self.cancel_size_all();
            self.cancel_all_thumbnails();
            self.thumbnails.borrow().release_root(root);
            return false;
        };
        if !current.starts_with(root) {
            return false;
        }
        self.stop_archive_worker();
        self.stop_archive_watch();
        self.cancel_size_all();
        self.cancel_all_thumbnails();
        self.thumbnails.borrow().release_root(root);
        let list = self.dir_list.borrow().clone();
        list.set_file(None::<&gio::File>);
        self.stop_watching();
        *self.current.borrow_mut() = None;
        *self.archive.borrow_mut() = None;
        self.archive_store.remove_all();
        self.loaded.set(false);
        *self.cell_bindings.borrow_mut() = HashMap::new();
        *self.cell_positions.borrow_mut() = Vec::new();
        self.list_cells.borrow_mut().clear();
        self.wanted.borrow_mut().clear();
        self.counts.set((0, 0));
        crate::log!(
            "folder",
            "released listing and handles under {} for {}",
            root.display(),
            current.display()
        );
        true
    }

    /// Re-read the folder if this view shows an administrator tab. GtkDirectoryList
    /// ignores `G_FILE_MONITOR_EVENT_MOVED` (gtk-4.22.4:gtk/gtkdirectorylist.c:790),
    /// and GVfs's admin backend reports a rename that way, so after an
    /// administrator file operation the old name stayed listed beside the new
    /// one. Re-reading after each administrator job keeps the grid true.
    pub fn reload_if_admin(&self) -> bool {
        if !self.tab_admin() {
            return false;
        }
        self.reload();
        true
    }

    /// Re-read the current folder, keeping the selection and the top item.
    pub fn reload(&self) {
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        let archive = self
            .archive
            .borrow()
            .as_ref()
            .map(|view| view.archive.clone());
        if let Some(archive) = archive {
            if let Some(process) = self.process.upgrade() {
                process.archive_cache().remove_path(&archive);
            }
            let rule = self.sort_rule.get();
            let anchor = self.first_visible_name();
            let wanted = self.wanted.borrow().clone();
            let selected = self.selected.get();
            self.set_folder(&folder, rule, anchor, true, true);
            *self.wanted.borrow_mut() = wanted;
            self.selected.set(selected);
            self.update_status();
            return;
        }
        // An explicit Refresh asks for a fresh total immediately.
        size::invalidate_path(&folder);
        // gtk_directory_list_set_file returns early for an equal GFile
        // (gtk-4.22.4:gtk/gtkdirectorylist.c, g_file_equal), so setting the
        // same folder again re-read nothing while set_folder reset this view's
        // own counts and selection: stale rows and a stuck highlight. A fresh
        // list also drops a stalled event queue, which `set_file` cannot.
        self.fresh_dir_list();
        let rule = self.sort_rule.get();
        let anchor = self.first_visible_name();
        let wanted = self.wanted.borrow().clone();
        let selected = self.selected.get();
        self.set_folder(&folder, rule, anchor, true, true);
        *self.wanted.borrow_mut() = wanted;
        self.selected.set(selected);
        self.update_status();
    }

    /// Re-sort after `view.set-sort`. A new attribute may need a fresh query;
    /// an order-only change re-sorts the model in place.
    pub fn set_sort(self: &Rc<Self>, rule: SortRule) {
        let previous = self.sort_rule.get();
        if previous == rule {
            return;
        }
        let old_attributes = sort::attributes(previous);
        let new_attributes = sort::attributes(rule);
        self.sort_rule.set(rule);
        self.sync_sort_indicator(rule);
        if old_attributes != new_attributes {
            let anchor = self.first_visible_name();
            *self.pending_anchor.borrow_mut() = anchor;
            self.scroll_top.set(false);
            self.loaded.set(false);
            self.started.set(Instant::now());
            self.first_logged.set(false);
            self.invalidate_scroll();
            let list = self.dir_list.borrow().clone();
            list.set_attributes(Some(new_attributes.as_str()));
            crate::log!(
                "folder",
                "re-listing for sort {} {} (the attribute list changed)",
                rule.by.as_str(),
                rule.order.as_str()
            );
        } else if let Some(sorter) = self.sorted.sorter().and_downcast::<gtk::CustomSorter>() {
            sorter.changed(gtk::SorterChange::Different);
            self.schedule_settle();
            crate::log!(
                "folder",
                "re-sorted by {} {}",
                rule.by.as_str(),
                rule.order.as_str()
            );
        }
    }

    /// Apply a `[view] show_hidden` change in place: the filter re-decides
    /// every name — `LessStrict` when hidden names are admitted, `MoreStrict`
    /// when they are dropped — with no re-listing and no folder reload, the
    /// same way a sort-order change re-sorts. The first visible name is kept
    /// as a scroll anchor, like a sort change keeps its place. The model's
    /// selection is re-asserted afterwards because GTK shifts item positions
    /// under a filter change; the app has already dropped hidden names from
    /// the model (`Process::apply_show_hidden`), so nothing invisible can
    /// stay selected.
    pub fn set_show_hidden(self: &Rc<Self>, show: bool) {
        if self.show_hidden.get() == show {
            return;
        }
        self.show_hidden.set(show);
        let anchor = self.first_visible_name();
        if let Some(filter) = self.filtered.filter().and_downcast::<gtk::CustomFilter>() {
            filter.changed(if show {
                gtk::FilterChange::LessStrict
            } else {
                gtk::FilterChange::MoreStrict
            });
        }
        self.rebuild_index();
        self.apply_selection();
        self.count_listed();
        self.update_status();
        if let Some(name) = anchor
            && let Some(position) = self.position_of_name(&name)
        {
            self.scroll_to_item(position);
        }
        crate::log!(
            "folder",
            "show_hidden is now {show}: {} of {} listed names are visible",
            self.selection.n_items(),
            self.dir_list.borrow().n_items()
        );
    }

    /// Set, replace or clear the file chooser's own rules and re-decide every
    /// listed name in place — the same way [`Self::set_show_hidden`] applies the
    /// hidden-files switch, with no re-listing and no folder reload, so the
    /// dialog keeps its scroll place and its thumbnails. `None` leaves the
    /// hidden-files switch as the only rule, which is what every grid in the
    /// main app has.
    ///
    /// The caller drops names the new rules hide from the **model**'s selection
    /// (a dialog has one grid, so it asks [`Self::listed_names`] what survived
    /// and toggles off the rest). Until it does, a hidden row is simply
    /// unselectable: GTK cannot select an item its model no longer shows.
    pub fn set_grid_filter(self: &Rc<Self>, filter: Option<GridFilter>) {
        let named = filter.is_some();
        *self.grid_filter.borrow_mut() = filter;
        let anchor = self.first_visible_name();
        if let Some(filter) = self.filtered.filter().and_downcast::<gtk::CustomFilter>() {
            // `Different`, not `MoreStrict`: a predicate this view has never run
            // can admit a name the hidden-files switch kept and drop one it kept
            // too, so neither direction is true of the change as a whole.
            filter.changed(gtk::FilterChange::Different);
        }
        self.rebuild_index();
        self.apply_selection();
        self.count_listed();
        self.update_status();
        if let Some(name) = anchor
            && let Some(position) = self.position_of_name(&name)
        {
            self.scroll_to_item(position);
        }
        crate::log!(
            "folder",
            "dialog grid filter {}: {} of {} listed names are visible",
            if named { "set" } else { "cleared" },
            self.selection.n_items(),
            self.dir_list.borrow().n_items()
        );
    }

    pub fn set_selection(&self, selection: &FileSelection) {
        *self.wanted.borrow_mut() = selection.names.iter().cloned().collect();
        self.selected.set(selection.names.len());
        self.update_status();
        if self.loaded.get() {
            self.apply_selection();
        }
    }

    /// Turn this grid's share of the one status line on or off. A split tile
    /// only writes it while it is the focused tile.
    pub fn set_status_gate(&self, on: bool) {
        self.status_gate.set(on);
        if on {
            self.update_status();
        }
    }

    pub fn refresh_status(&self) {
        self.update_status();
    }

    /// Put the view back on a tab's anchor without re-reading the folder.
    pub fn restore_anchor(&self, anchor: Option<OsString>, folder_memory: bool) {
        let stored = anchor.or_else(|| {
            folder_memory
                .then(|| {
                    self.current
                        .borrow()
                        .as_ref()
                        .and_then(|folder| self.anchors.borrow().get(folder).cloned())
                })
                .flatten()
        });
        if let Some(name) = stored
            && let Some(position) = self.position_of_name(&name)
        {
            crate::log_verbose!(
                "folder",
                "restoring scroll anchor {:?} at item {position}",
                name.to_string_lossy()
            );
            self.scroll_to_item(position);
            return;
        }
        if self.grid.is_mapped() || self.list.is_mapped() {
            self.scroll_to_item(0);
            self.presenter_scroller().vadjustment().set_value(0.0);
        }
    }

    pub fn apply_scale(self: &Rc<Self>, scale: f64) {
        self.scale.set(scale);
        for (cell, _) in self.list_cells.borrow().iter() {
            if let Some(image) = cell.first_child().and_downcast::<gtk::Image>() {
                image.set_pixel_size(scaled(ICON_ROW, scale));
            }
        }
        let children = self.grid.observe_children();
        for position in 0..children.n_items() {
            if let Some(item) = children.item(position).and_downcast::<gtk::Widget>()
                && let Some(cell) = item.first_child()
            {
                cell.set_size_request(scaled(CELL_W, scale), -1);
            }
        }
        self.schedule_cap();
        let items = self.grid.observe_children();
        for position in 0..items.n_items() {
            if let Some(item) = items.item(position).and_downcast::<gtk::ListItem>()
                && let Some(info) = item.item().and_downcast::<gio::FileInfo>()
                && let Some(cell) = item.child()
            {
                self.request_thumbnail(&info, &cell, &item, scale);
            }
        }
    }

    /// Give the grid keyboard focus after a tile-frame click. The cell click
    /// already does this; the empty part of a split tile needs the same.
    pub fn grab_grid_focus(&self) {
        if self.list_mode() {
            self.list.grab_focus();
        } else {
            self.grid.grab_focus();
        }
    }

    /// A 500 ms continuous-hover timer per cell. The tooltip may appear
    /// earlier through GTK browse mode, but no recursive work starts before
    /// this timer's own fresh dwell.
    fn attach_size_motion(self: &Rc<Self>, cell: &gtk::Box) {
        let motion = gtk::EventControllerMotion::new();
        let weak_enter = Rc::downgrade(self);
        let enter_cell = cell.downgrade();
        motion.connect_enter(move |_, _, _| {
            let Some(view) = weak_enter.upgrade() else {
                return;
            };
            let Some(cell) = enter_cell.upgrade() else {
                return;
            };
            let widget: gtk::Widget = cell.upcast();
            view.hover_enter(&widget);
        });
        let weak_leave = Rc::downgrade(self);
        let leave_cell = cell.downgrade();
        motion.connect_leave(move |_| {
            let Some(view) = weak_leave.upgrade() else {
                return;
            };
            let Some(cell) = leave_cell.upgrade() else {
                return;
            };
            let widget: gtk::Widget = cell.upcast();
            view.hover_leave(&widget);
        });
        cell.add_controller(motion);
    }

    fn bind_size_cell(&self, cell: &gtk::Widget, info: &gio::FileInfo, details: &str) {
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        let archive = self.archive.borrow().is_some();
        let name = info.name().into_os_string();
        let mut path = folder.join(&name);
        if !path.is_absolute() {
            path = std::path::absolute(&path).unwrap_or(path);
        }
        let binding = CellBinding {
            name,
            display_name: info.display_name().to_string(),
            modified: modified_text(info),
            revision: revision_from_info(info),
            root: RootIdentity {
                path,
                device: u64::from(info.attribute_uint32("unix::device")),
                inode: info.attribute_uint64("unix::inode"),
                modified_sec: info.attribute_uint64("time::modified") as i64,
                modified_nsec: (info.attribute_uint32("time::modified-usec") as i64) * 1_000,
            },
            details: details.to_string(),
            folder: !archive && info.file_type() == gio::FileType::Directory,
        };
        self.cell_bindings
            .borrow_mut()
            .insert(cell.clone(), binding);
    }

    fn unbind_size_cell(&self, cell: &gtk::Widget) {
        self.cell_bindings.borrow_mut().remove(cell);
        let hovered = self
            .size_hover
            .borrow()
            .as_ref()
            .is_some_and(|hover| hover.cell == *cell);
        if hovered {
            *self.size_hover.borrow_mut() = None;
            self.size_hover_gen.set(self.size_hover_gen.get() + 1);
            self.size_hover_delay.borrow_mut().leave();
        }
        let active = self
            .size_active
            .borrow()
            .as_ref()
            .is_some_and(|active| active.cell == *cell);
        if active {
            self.cancel_size_active();
        }
    }

    fn focused_tooltip_text(self: &Rc<Self>) -> Option<String> {
        let name = self
            .cursor
            .borrow()
            .name()
            .map(std::ffi::OsStr::to_os_string)
            .or_else(|| self.first_selected_name())?;
        let position = self.position_of_name(&name)?;
        let cell = self
            .cell_positions
            .borrow()
            .iter()
            .find(|(_, candidate)| *candidate == position)
            .map(|(cell, _)| cell.clone())?;
        self.query_tooltip_text(&cell, true)
    }

    fn query_tooltip_text(self: &Rc<Self>, cell: &gtk::Widget, keyboard: bool) -> Option<String> {
        let binding = self.cell_bindings.borrow().get(cell).cloned()?;
        if !binding.folder {
            return Some(binding.details);
        }
        if let Some(text) = self.active_tooltip_text(cell, &binding) {
            return Some(text);
        }
        if keyboard {
            // A keyboard/assistive request carries no pointer position; the
            // cell's own binding says which item it belongs to.
            self.start_size(cell, &binding, true);
            if let Some(text) = self.active_tooltip_text(cell, &binding) {
                return Some(text);
            }
        }
        Some(binding.details)
    }

    fn active_tooltip_text(&self, cell: &gtk::Widget, binding: &CellBinding) -> Option<String> {
        let active = self.size_active.borrow();
        let active = active.as_ref()?;
        (active.cell == *cell
            && active
                .model
                .matches(&binding.root, &binding.name, &binding.revision))
        .then(|| active.model.text())
    }

    fn hover_enter(self: &Rc<Self>, cell: &gtk::Widget) {
        let Some(binding) = self.cell_bindings.borrow().get(cell).cloned() else {
            return;
        };
        if !binding.folder {
            return;
        }
        if self
            .size_active
            .borrow()
            .as_ref()
            .is_some_and(|active| active.cell == *cell)
        {
            return;
        }
        let generation = self.size_hover_gen.get() + 1;
        self.size_hover_gen.set(generation);
        self.size_hover_delay
            .borrow_mut()
            .enter(self.size_service.now_ms());
        *self.size_hover.borrow_mut() = Some(SizeHover {
            cell: cell.clone(),
            generation,
        });
        self.cancel_size_active();
        let weak = Rc::downgrade(self);
        let cell = cell.clone();
        glib::timeout_add_local_once(Duration::from_millis(size::HOVER_DELAY_MS), move || {
            if let Some(view) = weak.upgrade() {
                view.hover_due(&cell, generation);
            }
        });
    }

    fn hover_due(self: &Rc<Self>, cell: &gtk::Widget, generation: u64) {
        let current = self
            .size_hover
            .borrow()
            .as_ref()
            .is_some_and(|hover| hover.cell == *cell && hover.generation == generation);
        if !current
            || !self
                .size_hover_delay
                .borrow()
                .due(self.size_service.now_ms())
        {
            return;
        }
        let Some(binding) = self.cell_bindings.borrow().get(cell).cloned() else {
            return;
        };
        if !binding.folder {
            return;
        }
        self.start_size(cell, &binding, false);
        self.refresh_size_tooltip(cell);
    }

    fn hover_leave(&self, cell: &gtk::Widget) {
        let hovered = self
            .size_hover
            .borrow()
            .as_ref()
            .is_some_and(|hover| hover.cell == *cell);
        if hovered {
            *self.size_hover.borrow_mut() = None;
            self.size_hover_gen.set(self.size_hover_gen.get() + 1);
            self.size_hover_delay.borrow_mut().leave();
        }
        let active = self
            .size_active
            .borrow()
            .as_ref()
            .is_some_and(|active| active.cell == *cell);
        if active {
            self.cancel_size_active();
        }
    }

    fn start_size(self: &Rc<Self>, cell: &gtk::Widget, binding: &CellBinding, keyboard: bool) {
        if !binding.folder {
            return;
        }
        self.cancel_size_active();
        let now = self.size_service.now_ms();
        let identity = size::TooltipIdentity {
            root: binding.root.clone(),
            name: binding.name.clone(),
            revision: binding.revision.clone(),
        };
        let mut model = size::TooltipModel::new(
            identity,
            binding.display_name.clone(),
            binding.modified.clone(),
        );
        crate::log_verbose!(
            "folder-size",
            "request {} (device {}, inode {})",
            binding.root.path.display(),
            binding.root.device,
            binding.root.inode
        );
        match self.size_service.request(binding.root.clone()) {
            size::RequestOutcome::Cached(hit) => {
                let age = now.saturating_sub(hit.completed_at_ms);
                crate::log_verbose!(
                    "folder-size",
                    "cache hit {}: {} contents, {} files, {} folders, age {} ms",
                    binding.root.path.display(),
                    fm_core::folder_size::format_bytes(hit.size.totals.contents_bytes),
                    hit.size.totals.files,
                    hit.size.totals.folders,
                    age
                );
                model.finish(fm_core::folder_size::ScanResult::Sized(hit.size), age, true);
                self.install_size_active(cell, model, None, keyboard, false);
            }
            size::RequestOutcome::Started(started) => {
                let stale = started.stale.is_some();
                model.start(started.stale.clone(), now);
                crate::log_verbose!(
                    "folder-size",
                    "start {} (stale shown: {stale})",
                    binding.root.path.display()
                );
                self.install_size_active(cell, model, Some(started), keyboard, false);
                self.ensure_size_poll();
            }
            size::RequestOutcome::Busy => {
                crate::log_verbose!(
                    "folder-size",
                    "queue full for {}; the current demand will retry",
                    binding.root.path.display()
                );
                model.start(None, now);
                self.install_size_active(cell, model, None, keyboard, true);
                self.schedule_size_retry(cell);
            }
            size::RequestOutcome::Stopped => {
                crate::log_verbose!(
                    "folder-size",
                    "service stopped for {}; showing unavailable",
                    binding.root.path.display()
                );
                model.finish(
                    fm_core::folder_size::ScanResult::Unavailable(
                        fm_core::folder_size::RootState::Unavailable,
                    ),
                    0,
                    false,
                );
                self.install_size_active(cell, model, None, keyboard, false);
            }
        }
    }

    fn install_size_active(
        &self,
        cell: &gtk::Widget,
        model: size::TooltipModel,
        started: Option<size::Started>,
        keyboard: bool,
        retry_pending: bool,
    ) {
        *self.size_active.borrow_mut() = Some(SizeActive {
            cell: cell.clone(),
            model,
            started,
            last_progress_version: 0,
            progress_throttle: size::ProgressThrottle::default(),
            generation: self.size_gen.get(),
            retry_pending,
            keyboard,
        });
    }

    fn cancel_size_active(&self) {
        let Some(active) = self.size_active.borrow_mut().take() else {
            return;
        };
        if let Some(started) = &active.started {
            self.size_service.cancel(started);
            crate::log_verbose!(
                "folder-size",
                "cancel {} (token {})",
                active.model.identity.root.path.display(),
                started.token
            );
        }
        self.size_gen.set(self.size_gen.get() + 1);
    }

    fn refresh_size_tooltip(&self, cell: &gtk::Widget) {
        let presentation = {
            let active = self.size_active.borrow();
            active
                .as_ref()
                .map(|active| (active.model.text(), active.keyboard))
        };
        let Some((text, keyboard)) = presentation else {
            return;
        };
        cell.update_property(&[gtk::accessible::Property::Description(&text)]);
        if let Some(label) = cell.last_child().and_downcast::<gtk::Label>() {
            label.update_property(&[gtk::accessible::Property::Description(&text)]);
        }
        if !keyboard {
            cell.trigger_tooltip_query();
        }
    }

    fn ensure_size_poll(self: &Rc<Self>) {
        if self.size_poll.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source =
            glib::timeout_add_local(Duration::from_millis(size::DEMAND_POLL_MS), move || {
                let Some(view) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                view.poll_size()
            });
        *self.size_poll.borrow_mut() = Some(source);
    }

    fn poll_size(self: &Rc<Self>) -> glib::ControlFlow {
        let Some(mut active) = self.size_active.borrow_mut().take() else {
            *self.size_poll.borrow_mut() = None;
            return glib::ControlFlow::Break;
        };
        if active.generation != self.size_gen.get() {
            *self.size_poll.borrow_mut() = None;
            return glib::ControlFlow::Break;
        }
        let cell = active.cell.clone();
        let mut changed = false;
        let mut keep = true;
        let event = active.started.as_ref().and_then(size::Started::try_next);
        if let Some(event) = event {
            let bound_token = active.started.as_ref().map(|started| started.token);
            if bound_token != Some(event.token) {
                crate::log!("folder-size", "rejected a result with another token");
                keep = false;
            }
            if keep {
                let binding = self.cell_bindings.borrow().get(&cell).cloned();
                match binding {
                    Some(binding)
                        if active.model.matches(
                            &binding.root,
                            &binding.name,
                            &binding.revision,
                        ) =>
                    {
                        let now = self.size_service.now_ms();
                        let age = now.saturating_sub(event.completed_at_ms);
                        let label = result_label(&event.result);
                        active.model.finish(event.result, age, event.cached);
                        crate::log_verbose!(
                            "folder-size",
                            "result {label} for {} (age {age} ms, cached {})",
                            active.model.identity.root.path.display(),
                            event.cached
                        );
                        active.started = None;
                        changed = true;
                    }
                    _ => {
                        crate::log_verbose!(
                            "folder-size",
                            "rejected a late result for a cell that no longer binds this folder"
                        );
                        keep = false;
                    }
                }
            }
        }
        if keep && let Some(started) = active.started.as_ref() {
            let (progress, version) = started.progress();
            if version != active.last_progress_version {
                let now = self.size_service.now_ms();
                if active.progress_throttle.should_show(now) {
                    active.last_progress_version = version;
                    active.model.set_progress(progress);
                    crate::log_verbose!(
                        "folder-size",
                        "progress for {}: {} files, {} folders",
                        active.model.identity.root.path.display(),
                        progress.files,
                        progress.folders
                    );
                    changed = true;
                }
            }
        }
        let has_demand = keep && active.started.is_some();
        if keep {
            *self.size_active.borrow_mut() = Some(active);
        }
        if changed {
            self.refresh_size_tooltip(&cell);
        }
        if has_demand {
            glib::ControlFlow::Continue
        } else {
            *self.size_poll.borrow_mut() = None;
            glib::ControlFlow::Break
        }
    }

    fn schedule_size_retry(self: &Rc<Self>, cell: &gtk::Widget) {
        let Some(generation) = self
            .size_active
            .borrow()
            .as_ref()
            .filter(|active| active.cell == *cell)
            .map(|active| active.generation)
        else {
            return;
        };
        let weak = Rc::downgrade(self);
        let cell = cell.clone();
        glib::timeout_add_local_once(Duration::from_millis(150), move || {
            if let Some(view) = weak.upgrade() {
                view.retry_size(&cell, generation);
            }
        });
    }

    fn retry_size(self: &Rc<Self>, cell: &gtk::Widget, generation: u64) {
        let pending = self.size_active.borrow().as_ref().is_some_and(|active| {
            active.cell == *cell && active.generation == generation && active.retry_pending
        });
        if !pending {
            return;
        }
        let keyboard = self
            .size_active
            .borrow()
            .as_ref()
            .is_some_and(|active| active.keyboard);
        let Some(binding) = self.cell_bindings.borrow().get(cell).cloned() else {
            return;
        };
        self.start_size(cell, &binding, keyboard);
        self.refresh_size_tooltip(cell);
    }

    fn cancel_size_all(&self) {
        *self.size_hover.borrow_mut() = None;
        self.size_hover_delay.borrow_mut().leave();
        self.size_hover_gen.set(self.size_hover_gen.get() + 1);
        self.cancel_size_active();
        self.size_gen.set(self.size_gen.get() + 1);
    }

    /// Scroll one listed name into view. Returns false when the folder no
    /// longer lists it, which is the "the user navigated away" case.
    pub fn reveal_name(&self, name: &std::ffi::OsStr) -> bool {
        let Some(position) = self.position_of_name(&name.to_os_string()) else {
            return false;
        };
        self.scroll_to_item(position);
        true
    }

    pub fn listed_names(&self) -> Vec<OsString> {
        (0..self.selection.n_items())
            .filter_map(|position| {
                self.selection
                    .item(position)
                    .and_downcast::<gio::FileInfo>()
                    .map(|info| info.name().into_os_string())
            })
            .collect()
    }

    fn info_for_name(&self, name: &OsString) -> Option<gio::FileInfo> {
        let indexed = self.index.borrow().get(name.as_os_str()).copied();
        if let Some(position) = indexed
            && let Some(info) = self
                .selection
                .item(position)
                .and_downcast::<gio::FileInfo>()
            && info.name().as_os_str() == name.as_os_str()
        {
            return Some(info);
        }
        (0..self.selection.n_items())
            .filter_map(|position| self.selection.item(position))
            .filter_map(|object| object.downcast::<gio::FileInfo>().ok())
            .find(|info| info.name().as_os_str() == name.as_os_str())
    }

    /// The model's selection becomes the drag set. An unselected pressed item
    /// is made the only selection first, through the model, exactly as a
    /// plain click would.
    fn drag_items(&self, name: OsString) -> Vec<DragItem> {
        let Some(process) = self.process.upgrade() else {
            return Vec::new();
        };
        if let Some(tab) = self.tab {
            process.focus_tab(self.window, tab);
        }
        let selected = self
            .wanted
            .borrow()
            .iter()
            .any(|candidate| candidate.as_os_str() == name.as_os_str());
        if !selected {
            process.file_click_tab(self.window, self.tab, ClickRequest::Plain(name));
        }
        let Some(folder) = self.current.borrow().clone() else {
            return Vec::new();
        };
        let names = self.wanted.borrow().clone();
        names
            .into_iter()
            .map(|name| {
                let is_dir = self
                    .info_for_name(&name)
                    .is_some_and(|info| info.file_type() == gio::FileType::Directory);
                DragItem {
                    path: folder.join(name),
                    is_dir,
                }
            })
            .collect()
    }

    fn setup_cell_drag_source(
        self: &Rc<Self>,
        cell: &gtk::Box,
        item: glib::WeakRef<gtk::ListItem>,
    ) {
        let source = gtk::DragSource::new();
        source.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
        let weak = Rc::downgrade(self);
        let scale = self.scale.clone();
        // The icon widget is built in prepare and handed to GTK's own
        // `GtkDragIcon` in drag-begin. This cell keeps it alive until the drag
        // ends, so its theme colours and badge survive the whole drag.
        let icon_widget: Rc<RefCell<Option<gtk::Widget>>> = Rc::new(RefCell::new(None));
        {
            let icon_widget = icon_widget.clone();
            let scale = scale.clone();
            let actions = source.clone();
            source.connect_prepare(move |_, _, _| {
                dnd::prepare_drag();
                icon_widget.borrow_mut().take();
                let view = weak.upgrade()?;
                if view.tab_admin() {
                    crate::log!("dnd", "dragging out is off in an administrator tab");
                    return None;
                }
                let item = item.upgrade()?;
                let info = item.item().and_downcast::<gio::FileInfo>()?;
                let name = info.name().into_os_string();
                let items = view.drag_items(name.clone());
                if items.is_empty() {
                    return None;
                }
                let first = items
                    .first()
                    .and_then(|item| item.path.file_name())
                    .map(std::ffi::OsString::from);
                let drag_info = first.and_then(|name| view.info_for_name(&name));
                let icon =
                    drag_info
                        .as_ref()
                        .and_then(|info| match file_icon::for_file_info(info) {
                            FileIcon::Folder => info.icon(),
                            FileIcon::App(icon) => Some(icon),
                            FileIcon::Placeholder => None,
                        });
                let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
                dnd::set_internal_drag(items.clone());
                let widget = dnd::drag_icon(icon.as_ref(), items.len(), scale.get());
                *icon_widget.borrow_mut() = Some(widget);
                crate::log!(
                    "dnd",
                    "prepare: {} item(s), first {}",
                    items.len(),
                    items
                        .first()
                        .map(|item| item.path.display().to_string())
                        .unwrap_or_default()
                );
                let content = if view.archive.borrow().is_some() {
                    actions.set_actions(gdk::DragAction::COPY);
                    view.archive_export_content(&paths)
                } else {
                    actions.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
                    dnd::content_for(&paths)
                };
                if content.is_none() {
                    icon_widget.borrow_mut().take();
                }
                content
            });
        }
        {
            let scale = scale.clone();
            let icon_widget = icon_widget.clone();
            source.connect_drag_begin(move |_, drag| {
                crate::log!(
                    "dnd",
                    "drag-begin: actions {}, selected {}, modifiers {}",
                    dnd::actions_text(drag.actions()),
                    dnd::action_text(dnd::unique_action(drag.selected_action())),
                    dnd::current_modifiers_text()
                );
                drag.connect_selected_action_notify(|drag| {
                    crate::log_verbose!(
                        "dnd",
                        "drag selected-action changed: {} (actions {})",
                        dnd::action_text(dnd::unique_action(drag.selected_action())),
                        dnd::actions_text(drag.actions())
                    );
                });
                let Some(widget) = icon_widget.borrow().clone() else {
                    return;
                };
                let drag_icon = gtk::DragIcon::for_drag(drag);
                drag_icon.set_child(Some(&widget));
                let hot = scaled(ICON_GRID, scale.get()) / 2;
                drag.set_hotspot(hot, hot);
            });
        }
        let weak_end = Rc::downgrade(self);
        let end_icon = icon_widget.clone();
        source.connect_drag_end(move |_, drag, delete_data| {
            let modifiers = dnd::current_modifiers_text();
            dnd::clear_internal_drag();
            end_icon.borrow_mut().take();
            gtk::DragIcon::for_drag(drag).set_child(None::<&gtk::Widget>);
            // GTK4 sets `delete_data` when a drop succeeds with MOVE, and
            // Firefox/Zen reports MOVE on every Wayland drop. Honouring it
            // would destroy sources on a copy drag; the drop side moves.
            crate::log!(
                "dnd",
                "drag-end: selected {:?}, action {}, delete_data={} (ignored), modifiers {}",
                drag.selected_action(),
                dnd::action_text(dnd::unique_action(drag.selected_action())),
                delete_data,
                modifiers
            );
            if let Some(view) = weak_end.upgrade()
                && let Some(process) = view.process.upgrade()
            {
                process.drag_finished(view.window);
            }
        });
        let weak_cancel = Rc::downgrade(self);
        let cancel_icon = icon_widget;
        source.connect_drag_cancel(move |_, drag, _| {
            dnd::clear_internal_drag();
            cancel_icon.borrow_mut().take();
            gtk::DragIcon::for_drag(drag).set_child(None::<&gtk::Widget>);
            if let Some(view) = weak_cancel.upgrade()
                && let Some(process) = view.process.upgrade()
            {
                process.drag_finished(view.window);
            }
            false
        });
        cell.add_controller(source);
    }

    fn setup_cell_drop_target(
        self: &Rc<Self>,
        cell: &gtk::Box,
        item: glib::WeakRef<gtk::ListItem>,
    ) {
        let weak = Rc::downgrade(self);
        let folder: Rc<dyn Fn() -> Option<PathBuf>> = Rc::new(move || {
            let view = weak.upgrade()?;
            if view.tab_admin() {
                return None;
            }
            let item = item.upgrade()?;
            let info = item.item().and_downcast::<gio::FileInfo>()?;
            if info.file_type() != gio::FileType::Directory {
                return None;
            }
            let folder = view.current.borrow().clone()?;
            Some(folder.join(info.name()))
        });
        dnd::attach_folder_target(
            cell,
            self.process.clone(),
            self.window,
            folder,
            Some("only folders are drop targets"),
            None,
        );
    }

    /// Every cell's bounds in the viewport root's coordinates. `compute_bounds`
    /// accounts for the grid's scroll transform, so the same rectangles work
    /// for a single tab and for a split tile.
    fn cell_rects(&self) -> Vec<dnd::DropRect> {
        if self.list_mode() {
            return list_row_bounds(&self.list_cells.borrow()[..], &self.body)
                .into_iter()
                .map(|(_, bounds)| dnd::DropRect {
                    x: f64::from(bounds.x()),
                    y: f64::from(bounds.y()),
                    width: f64::from(bounds.width()),
                    height: f64::from(bounds.height()),
                })
                .collect();
        }
        let mut rects = Vec::new();
        let mut child = self.grid.first_child();
        while let Some(widget) = child {
            if let Some(bounds) = widget.compute_bounds(&self.body) {
                rects.push(dnd::DropRect {
                    x: f64::from(bounds.x()),
                    y: f64::from(bounds.y()),
                    width: f64::from(bounds.width()),
                    height: f64::from(bounds.height()),
                });
            }
            child = widget.next_sibling();
        }
        rects
    }

    fn attach_background_drop_target(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let folder: Rc<dyn Fn() -> Option<PathBuf>> = Rc::new(move || {
            let view = weak.upgrade()?;
            if view.tab_admin() {
                return None;
            }
            view.current.borrow().clone()
        });
        // The viewport root owns the background, not the grid: the grid's own
        // allocation ends at its content, which leaves the padding and the
        // space below a short listing without a target. A cell still owns its
        // own point, so a file cell's refusal never becomes a background
        // transfer.
        let weak_rects = Rc::downgrade(self);
        let mask: Rc<dyn Fn(f64, f64) -> bool> = Rc::new(move |x, y| {
            let Some(view) = weak_rects.upgrade() else {
                return false;
            };
            dnd::background_owns(x, y, &view.cell_rects())
        });
        dnd::attach_folder_target(
            &self.body,
            self.process.clone(),
            self.window,
            folder,
            None,
            Some(mask),
        );
    }

    /// A press in empty space starts a rubber band. A press on a cell is left
    /// to the cell's existing `DragSource`; the sequence is claimed only once
    /// the pointer passes GTK's drag threshold, so a short press still reaches
    /// the normal click and double-click handlers.
    fn attach_rubber_band(self: &Rc<Self>) {
        let gesture = gtk::GestureDrag::new();
        gesture.set_button(1);
        {
            let weak = Rc::downgrade(self);
            gesture.connect_drag_begin(move |gesture, _, _| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                view.cancel_rubber();
                // The column view's own rubber band owns empty-space drags in
                // list mode; the scroller must not compete with it.
                if view.list_mode() {
                    return;
                }
                let Some((x, y)) = pointer_in_body(&view.body, gesture.current_event().as_ref())
                else {
                    return;
                };
                let cells = view.cell_hit_rects();
                if cell_at(x, y, &cells).is_some() {
                    // The cell's own drag source owns this press.
                    return;
                }
                let Some(tab) = view.source_tab() else {
                    return;
                };
                let Some(folder) = view.current.borrow().clone() else {
                    return;
                };
                crate::log_verbose!(
                    "rubber",
                    "press in empty space at ({x:.1}, {y:.1}) in {}",
                    folder.display()
                );
                *view.rubber.borrow_mut() = Some(RubberDrag {
                    start: (x, y),
                    tab,
                    folder,
                    started: false,
                });
            });
        }
        {
            let weak = Rc::downgrade(self);
            gesture.connect_drag_update(move |gesture, _, _| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let Some(mut drag) = view.rubber.borrow_mut().take() else {
                    return;
                };
                if !view.source_still_valid(&drag) {
                    view.cancel_rubber();
                    return;
                }
                let Some((x, y)) = pointer_in_body(&view.body, gesture.current_event().as_ref())
                else {
                    *view.rubber.borrow_mut() = Some(drag);
                    return;
                };
                if !drag.started {
                    let threshold = gtk::Settings::default()
                        .map_or(8.0, |settings| f64::from(settings.gtk_dnd_drag_threshold()));
                    if !drag_passes_threshold(x - drag.start.0, y - drag.start.1, threshold) {
                        *view.rubber.borrow_mut() = Some(drag);
                        return;
                    }
                    if !gesture.set_state(gtk::EventSequenceState::Claimed) {
                        return;
                    }
                    drag.started = true;
                    crate::log_verbose!("rubber", "claimed the empty-space drag");
                }
                let rect = view.visible_rubber_rect(drag.start, (x, y));
                let cells = view.cell_hit_rects();
                let hits = rubber_hits(rect, &cells);
                view.update_rubber_overlay(rect);
                view.show_rubber_hits(&hits);
                *view.rubber.borrow_mut() = Some(drag);
            });
        }
        {
            let weak = Rc::downgrade(self);
            gesture.connect_drag_end(move |gesture, _, _| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let Some(drag) = view.rubber.borrow_mut().take() else {
                    return;
                };
                if !drag.started {
                    return;
                }
                let Some((x, y)) = pointer_in_body(&view.body, gesture.current_event().as_ref())
                else {
                    view.cancel_rubber();
                    return;
                };
                let rect = view.visible_rubber_rect(drag.start, (x, y));
                let cells = view.cell_hit_rects();
                let mut positions = rubber_hits(rect, &cells);
                positions.sort_unstable();
                let hits: Vec<OsString> = positions
                    .iter()
                    .filter_map(|position| view.name_at(*position))
                    .collect();
                let modifiers = gesture
                    .current_event()
                    .map(|event| event.modifier_state())
                    .unwrap_or_else(gdk::ModifierType::empty);
                let ctrl = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
                let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
                view.clear_rubber();
                if !view.source_still_valid(&drag) {
                    crate::log_verbose!("rubber", "source tab or folder changed; cancelled");
                    return;
                }
                crate::log!(
                    "rubber",
                    "release at ({x:.1}, {y:.1}): {} hit(s), ctrl={ctrl}, shift={shift}",
                    hits.len()
                );
                if let Some(process) = view.process.upgrade() {
                    process.selection_drag_tab(view.window, drag.tab, &hits, ctrl, shift);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            gesture.connect_cancel(move |_, _| {
                if let Some(view) = weak.upgrade() {
                    view.cancel_rubber();
                }
            });
        }
        self.body.add_controller(gesture);
    }

    /// The tab this view acts on: its own tile id, or the focused tab for the
    /// single folder page.
    fn source_tab(&self) -> Option<TabId> {
        if let Some(tab) = self.tab {
            return Some(tab);
        }
        let process = self.process.upgrade()?;
        process
            .window_snapshot(self.window)
            .map(|window| window.focused_tab)
    }

    /// Whether the gesture still belongs to the tab and folder it started in.
    fn source_still_valid(&self, drag: &RubberDrag) -> bool {
        let Some(process) = self.process.upgrade() else {
            return false;
        };
        // The single folder page follows the model's focused tab. A split tile
        // has its own tab id and remains valid while another tile is focused.
        process.drag_source_valid(self.window, drag.tab, &drag.folder, self.tab.is_none())
    }

    /// Realized cells with their current viewport bounds. Recycled cells are
    /// read from the live binding map on every motion, never from a stale
    /// snapshot.
    fn cell_hit_rects(&self) -> Vec<(u32, RubberRect)> {
        let cells = self.cell_positions.borrow().clone();
        cells
            .into_iter()
            .filter_map(|(cell, position)| {
                cell.compute_bounds(&self.body).map(|bounds| {
                    (
                        position,
                        RubberRect {
                            x: f64::from(bounds.x()),
                            y: f64::from(bounds.y()),
                            width: f64::from(bounds.width()),
                            height: f64::from(bounds.height()),
                        },
                    )
                })
            })
            .collect()
    }

    fn visible_rubber_rect(&self, start: (f64, f64), current: (f64, f64)) -> RubberRect {
        clip_rect(
            normalize_rect(start.0, start.1, current.0, current.1),
            f64::from(self.body.width()),
            f64::from(self.body.height()),
        )
    }

    fn update_rubber_overlay(&self, rect: RubberRect) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            self.rubber_rect.set_visible(false);
            return;
        }
        self.rubber_rect.set_visible(true);
        self.rubber_layer.move_(&self.rubber_rect, rect.x, rect.y);
        self.rubber_rect.set_size_request(
            rect.width.round().max(1.0) as i32,
            rect.height.round().max(1.0) as i32,
        );
    }

    fn show_rubber_hits(&self, hits: &[u32]) {
        let hits: HashSet<u32> = hits.iter().copied().collect();
        let cells = self.cell_positions.borrow().clone();
        for (cell, position) in cells {
            if hits.contains(&position) {
                cell.add_css_class("gl-rubber-hit");
            } else {
                cell.remove_css_class("gl-rubber-hit");
            }
        }
    }

    fn clear_rubber_highlights(&self) {
        for (cell, _) in self.cell_positions.borrow().iter() {
            cell.remove_css_class("gl-rubber-hit");
        }
    }

    fn clear_rubber(&self) {
        let had = self.rubber.borrow_mut().take().is_some();
        self.rubber_rect.set_visible(false);
        self.clear_rubber_highlights();
        if had {
            crate::log_verbose!("rubber", "cleared the rectangle and temporary highlights");
        }
    }

    /// Cancel the gesture and overlay without touching the model selection.
    fn cancel_rubber(&self) {
        self.clear_rubber();
    }

    fn click_item(&self, name: OsString, modifiers: gdk::ModifierType) {
        let order = self.listed_names();
        let request = click_request(
            modifiers.contains(gdk::ModifierType::CONTROL_MASK),
            modifiers.contains(gdk::ModifierType::SHIFT_MASK),
            name,
            &order,
        );
        if let Some(process) = self.process.upgrade() {
            process.file_click_tab(self.window, self.tab, request);
        }
    }

    fn right_click_item(&self, name: OsString, anchor: Option<gtk::Widget>) {
        let Some(anchor) = anchor else {
            return;
        };
        if let Some(process) = self.process.upgrade() {
            process.right_click_item(self.window, self.tab, name, &anchor);
        }
    }

    fn background_click(&self, folder: PathBuf, anchor: Option<gtk::Widget>, at: (f64, f64)) {
        let Some(anchor) = anchor else {
            return;
        };
        if let Some(process) = self.process.upgrade() {
            process.right_click_background(self.window, self.tab, folder, &anchor, at);
        }
    }

    fn open_position(&self, position: u32) {
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        let Some(info) = self
            .selection
            .item(position)
            .and_downcast::<gio::FileInfo>()
        else {
            return;
        };
        let path = folder.join(info.name());
        let Some(process) = self.process.upgrade() else {
            return;
        };
        if let Some(entry) = self.archive_entry(&info) {
            if entry.is_folder() {
                process.nav_go_path(self.window, path);
            } else if let Some(path) = path.to_str() {
                process.dispatch_for_window(
                    self.window,
                    fm_core::command::Caller::Ui,
                    fm_core::command::Invocation::new(
                        "file.open",
                        vec![("paths".to_string(), path.to_string())],
                    ),
                );
            } else if let Some(ui) = process.window(self.window) {
                ui.show_summary(
                    "This entry's name isn't valid UTF-8, so Gimbal can't open it.",
                    None,
                );
            }
            return;
        }
        process.open_path(self.window, path);
    }

    /// The content provider for a drag out of the archive this view lists.
    /// It offers the private value and, under the cap, ordinary file formats.
    fn archive_export_content(&self, paths: &[PathBuf]) -> Option<gdk::ContentProvider> {
        let (archive, index) = {
            let view = self.archive.borrow();
            let view = view.as_ref()?;
            (view.archive.clone(), view.index.clone())
        };
        let export = crate::archive_export::ArchiveExport::new(
            archive,
            index.as_deref(),
            paths,
            false,
            self.process.clone(),
            self.window,
        )?;
        if export.shows_too_large() {
            self.status.show_summary(crate::archive_export::TOO_LARGE);
        }
        Some(export.upcast::<gdk::ContentProvider>())
    }

    /// The A1 entry behind a synthetic row, found through the current archive
    /// view's inner folder and the row's own name.
    fn archive_entry(&self, info: &gio::FileInfo) -> Option<Entry> {
        let view = self.archive.borrow();
        let view = view.as_ref()?;
        let index = view.index.as_ref()?;
        index.entry(&view.inner.join(info.name())).cloned()
    }

    fn schedule_cap(self: &Rc<Self>) {
        if self.cap_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(view) = weak.upgrade() {
                view.cap_pending.set(false);
                view.update_cap();
            }
        });
    }

    fn update_cap(&self) {
        let width = self.scroller.hadjustment().page_size() as i32;
        let cap = max_columns(width, self.scale.get()).clamp(1, MAX_COLUMNS as i32) as u32;
        if self.grid.max_columns() != cap {
            self.grid.set_max_columns(cap);
        }
        crate::log_verbose!(
            "folder",
            "viewport {width} px at scale {:.2} -> cap {cap}",
            self.scale.get()
        );
    }

    fn schedule_anchor(self: &Rc<Self>) {
        let generation = self.scroll_gen.get() + 1;
        self.scroll_gen.set(generation);
        let weak = Rc::downgrade(self);
        // No SourceId is kept: `SourceId::remove` panics once a source has
        // fired, and a navigation can race a timer that is already due. The
        // generation makes every older timer a harmless no-op instead.
        glib::timeout_add_local_once(Duration::from_millis(ANCHOR_DEBOUNCE_MS), move || {
            if let Some(view) = weak.upgrade()
                && view.scroll_gen.get() == generation
            {
                view.record_anchor();
            }
        });
    }

    fn invalidate_scroll(&self) {
        // Older 300 ms timers see the new generation and do nothing.
        self.scroll_gen.set(self.scroll_gen.get() + 1);
    }

    fn record_anchor(&self) {
        let Some(name) = self.first_visible_name() else {
            return;
        };
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        self.anchors.borrow_mut().insert(folder, name.clone());
        if let Some(process) = self.process.upgrade() {
            process.record_scroll_anchor_for(self.window, self.tab, name);
        }
    }

    fn first_visible_name(&self) -> Option<OsString> {
        if self.list_mode() {
            return self.list_first_visible_name();
        }
        let height = self.grid.height().max(1) as f32;
        let mut best: Option<(f32, u32)> = None;
        let positions = self.cell_positions.borrow();
        let mut child = self.grid.first_child();
        while let Some(widget) = child {
            let cell = widget.first_child().unwrap_or_else(|| widget.clone());
            let position = positions
                .iter()
                .find(|(candidate, _)| candidate == &cell)
                .or_else(|| positions.iter().find(|(candidate, _)| candidate == &widget))
                .map(|(_, position)| *position);
            if let Some(position) = position
                && let Some(bounds) = widget.compute_bounds(&self.grid)
            {
                let top = bounds.y();
                if top + bounds.height() > 0.0
                    && top < height
                    && best.is_none_or(|(best_top, _)| top < best_top)
                {
                    best = Some((top, position));
                }
            }
            child = widget.next_sibling();
        }
        best.and_then(|(_, position)| self.name_at(position))
    }

    /// The first realised row whose bottom is still in the viewport, in the
    /// same place the grid's cell walk finds it.
    fn list_first_visible_name(&self) -> Option<OsString> {
        let height = self.list.height().max(1) as f32;
        let mut best: Option<(f32, u32)> = None;
        for (position, bounds) in list_row_bounds(&self.list_cells.borrow()[..], &self.list) {
            let top = bounds.y();
            if top + bounds.height() > 0.0
                && top < height
                && best.is_none_or(|(best_top, _)| top < best_top)
            {
                best = Some((top, position));
            }
        }
        best.and_then(|(_, position)| self.name_at(position))
    }

    fn name_at(&self, position: u32) -> Option<OsString> {
        self.selection
            .item(position)
            .and_downcast::<gio::FileInfo>()
            .map(|info| info.name().into_os_string())
    }

    /// `GridView::scroll_to` asserts the position is in the list
    /// (`gtkgridview.c`), so an empty folder or a stale index position must
    /// not reach it (Claude's P2i review: opening an empty folder logged a
    /// Gtk-CRITICAL).
    fn scroll_to_item(&self, position: u32) {
        if position < self.selection.n_items() {
            if self.list_mode() {
                self.list
                    .scroll_to(position, None, gtk::ListScrollFlags::NONE, None);
            } else {
                self.grid
                    .scroll_to(position, gtk::ListScrollFlags::NONE, None);
            }
        }
    }

    fn restore_scroll(&self) {
        let anchor = self.pending_anchor.borrow_mut().take();
        let top = self.scroll_top.replace(false);
        if let Some(name) = anchor.as_ref() {
            if let Some(position) = self
                .index
                .borrow()
                .get(name.as_os_str())
                .copied()
                .or_else(|| self.position_of_name(name))
            {
                crate::log_verbose!(
                    "folder",
                    "restoring scroll anchor {:?} at item {position}",
                    name.to_string_lossy()
                );
                self.scroll_to_item(position);
                return;
            }
            crate::log!(
                "folder",
                "scroll anchor {:?} is gone; opening at the top",
                name.to_string_lossy()
            );
        }
        if (top || anchor.is_none()) && (self.grid.is_mapped() || self.list.is_mapped()) {
            self.scroll_to_item(0);
            self.presenter_scroller().vadjustment().set_value(0.0);
        }
    }

    fn position_of_name(&self, name: &OsString) -> Option<u32> {
        if let Some(position) = self.index.borrow().get(name.as_os_str()).copied()
            && self
                .selection
                .item(position)
                .and_downcast::<gio::FileInfo>()
                .is_some_and(|info| info.name().as_os_str() == name.as_os_str())
        {
            return Some(position);
        }
        (0..self.selection.n_items()).find(|position| {
            self.selection
                .item(*position)
                .and_downcast::<gio::FileInfo>()
                .is_some_and(|info| info.name().as_os_str() == name.as_os_str())
        })
    }

    fn finished(&self) {
        if self.archive.borrow().is_some() {
            return;
        }
        let list = self.dir_list.borrow().clone();
        if let Some(error) = list.error() {
            self.show_error(&error.to_string());
            return;
        }
        self.loaded.set(true);
        crate::log!(
            "folder",
            "listing complete: {} items ({} visible) in {} ms",
            list.n_items(),
            self.selection.n_items(),
            self.started.get().elapsed().as_millis()
        );
        self.rebuild_index();
        self.apply_selection();
        self.count_listed();
        self.update_status();
        self.restore_scroll();
    }

    fn show_error(&self, message: &str) {
        let path = self
            .current
            .borrow()
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        crate::log!("folder", "cannot read {path}: {message}");
        self.error.set_text(message);
        self.error_back.set_visible(true);
        self.error_box.set_visible(true);
        self.counts.set((0, 0));
        self.selected.set(0);
        self.update_status();
    }

    fn schedule_settle(self: &Rc<Self>) {
        if !self.loaded.get() || self.settle_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(view) = weak.upgrade() {
                view.settle_pending.set(false);
                if view.loaded.get() {
                    // A live listing change is a known change to this root's
                    // entries; invalidate its total conservatively.
                    if let Some(folder) = view.current.borrow().clone() {
                        size::invalidate_path(&folder);
                    }
                    view.rebuild_index();
                    view.apply_selection();
                    view.count_listed();
                    view.update_status();
                }
            }
        });
    }

    fn rebuild_index(&self) {
        let mut index = HashMap::with_capacity(self.selection.n_items() as usize);
        for position in 0..self.selection.n_items() {
            if let Some(info) = self
                .selection
                .item(position)
                .and_downcast::<gio::FileInfo>()
            {
                index.insert(info.name().into_os_string(), position);
            }
        }
        *self.index.borrow_mut() = index;
    }

    fn apply_selection(&self) {
        let names = self.wanted.borrow().clone();
        let total = self.selection.n_items();
        self.applying_selection.set(true);
        if names.is_empty() {
            self.selection.unselect_all();
            self.cursor.borrow_mut().reset();
            self.update_all_label_modes();
            self.applying_selection.set(false);
            return;
        }
        if total > 0 && names.len() == total as usize {
            self.selection.select_all();
        } else {
            self.selection.unselect_all();
            let index = self.index.borrow();
            if !index.is_empty() {
                for name in &names {
                    if let Some(position) = index.get(name.as_os_str()) {
                        self.selection.select_item(*position, false);
                    }
                }
                drop(index);
            } else {
                drop(index);
                for position in 0..total {
                    let Some(info) = self
                        .selection
                        .item(position)
                        .and_downcast::<gio::FileInfo>()
                    else {
                        continue;
                    };
                    if names
                        .iter()
                        .any(|name| name.as_os_str() == info.name().as_os_str())
                    {
                        self.selection.select_item(position, false);
                    }
                }
            }
        }
        self.applying_selection.set(false);
        // Applying a passive/model selection must not reset an explicit cursor.
        // Keep it by name while the file is still listed; a removed item falls
        // back to the first selected item in visible order (never a name-sorted
        // set's arbitrary first name).
        let fallback = self.first_selected_name();
        let mut cursor = self.cursor.borrow_mut();
        cursor.reapply(|listed| self.is_listed(listed), fallback);
        drop(cursor);
        self.update_all_label_modes();
    }

    fn first_selected_name(&self) -> Option<OsString> {
        let wanted = self.wanted.borrow();
        (0..self.selection.n_items()).find_map(|position| {
            let info = self
                .selection
                .item(position)
                .and_downcast::<gio::FileInfo>()?;
            wanted
                .iter()
                .any(|name| name.as_os_str() == info.name().as_os_str())
                .then(|| info.name().into_os_string())
        })
    }

    fn is_listed(&self, name: &std::ffi::OsStr) -> bool {
        if self.index.borrow().contains_key(name) {
            return true;
        }
        (0..self.selection.n_items()).any(|position| {
            self.selection
                .item(position)
                .and_downcast::<gio::FileInfo>()
                .is_some_and(|info| info.name().as_os_str() == name)
        })
    }

    fn count_listed(&self) {
        let mut folders: u32 = 0;
        let total = self.selection.n_items();
        for position in 0..total {
            if let Some(info) = self
                .selection
                .item(position)
                .and_downcast::<gio::FileInfo>()
                && info.file_type() == gio::FileType::Directory
            {
                folders += 1;
            }
        }
        self.counts
            .set((u64::from(total - folders), u64::from(folders)));
    }

    fn update_status(&self) {
        if !self.status_gate.get() {
            return;
        }
        let (files, folders) = self.counts.get();
        self.status.set_status(crate::folder::selection_status(
            files,
            folders,
            &self.selection_entries(),
        ));
        let tooltip = self
            .wanted
            .borrow()
            .first()
            .and_then(|name| self.info_for_name(name))
            .map(|info| details_for(&info));
        self.grid.set_tooltip_text(tooltip.as_deref());
        // Keep keyboard/assistive queries reachable even with no selection;
        // the handler only claims them when a focused item resolves.
        self.grid.set_has_tooltip(true);
    }

    fn selection_entries(&self) -> Vec<SelectionEntry> {
        self.wanted
            .borrow()
            .iter()
            .map(|name| {
                let info = self.info_for_name(name);
                SelectionEntry {
                    name: info
                        .as_ref()
                        .map(|info| info.display_name().to_string())
                        .unwrap_or_else(|| name.to_string_lossy().into_owned()),
                    is_folder: info
                        .as_ref()
                        .is_some_and(|info| info.file_type() == gio::FileType::Directory),
                    size: info.as_ref().and_then(|info| {
                        (info.file_type() != gio::FileType::Directory && info.size() >= 0)
                            .then_some(info.size() as u64)
                    }),
                }
            })
            .collect()
    }

    fn update_label_mode(&self, cell: &gtk::Widget, name: &OsString) {
        let Some(label) = cell.last_child().and_downcast::<gtk::Label>() else {
            return;
        };
        let selected = self
            .wanted
            .borrow()
            .iter()
            .any(|candidate| candidate.as_os_str() == name.as_os_str());
        let (lines, ellipsize) = label_mode(selected);
        label.set_lines(lines);
        label.set_ellipsize(ellipsize);
    }

    fn update_all_label_modes(&self) {
        let cells = self.cell_positions.borrow().clone();
        for (cell, position) in cells {
            if let Some(name) = self.name_at(position) {
                self.update_label_mode(&cell, &name);
            }
        }
    }

    /// Redraw the type icon of every bound cell after the default apps
    /// changed. A cell showing a thumbnail or the folder SVG holds a paintable
    /// and keeps it; only cells drawn from an app icon or the placeholder are
    /// refreshed. No listing reload and no rebind happen.
    fn refresh_app_icons(&self) {
        let cells = self.cell_positions.borrow().clone();
        for (cell, position) in cells {
            let Some(image) = cell.first_child().and_downcast::<gtk::Image>() else {
                continue;
            };
            if image.paintable().is_some() {
                continue;
            }
            let Some(name) = self.name_at(position) else {
                continue;
            };
            let Some(info) = self.info_for_name(&name) else {
                continue;
            };
            show_type_icon(&image, &info);
        }
    }

    fn key_pressed(
        self: &Rc<Self>,
        key: gdk::Key,
        modifiers: gdk::ModifierType,
    ) -> glib::Propagation {
        // A keyboard/assistive request cancels on dismissal like the pointer
        // path; GTK 4.22 emits no tooltip query from a bare key press.
        let keyboard_demand = self
            .size_active
            .borrow()
            .as_ref()
            .is_some_and(|active| active.keyboard);
        if key == gdk::Key::Escape && keyboard_demand {
            self.cancel_size_active();
            return glib::Propagation::Proceed;
        }
        let count = self.selection.n_items();
        if count == 0 {
            return glib::Propagation::Proceed;
        }
        let position = self
            .cursor_position()
            .or_else(|| self.selected_position())
            .unwrap_or(0)
            .min(count - 1);
        let columns = if self.list_mode() {
            1
        } else {
            self.column_count().max(1)
        };
        // Page moves use the visible viewport, not the grid's full scrollable
        // height, and the realised row pitch, which grows when a selected name
        // wraps to several lines.
        let row_height = if self.list_mode() {
            self.list_row_height()
        } else {
            self.measured_row_height()
        };
        let rows = visible_page_rows(
            self.presenter_scroller().vadjustment().page_size(),
            row_height,
        );
        let move_key = match key {
            gdk::Key::Left if !self.list_mode() => Some(GridKey::Left),
            gdk::Key::Right if !self.list_mode() => Some(GridKey::Right),
            gdk::Key::Up => Some(GridKey::Up),
            gdk::Key::Down => Some(GridKey::Down),
            gdk::Key::Home => Some(GridKey::Home),
            gdk::Key::End => Some(GridKey::End),
            gdk::Key::Page_Up => Some(GridKey::PageUp),
            gdk::Key::Page_Down => Some(GridKey::PageDown),
            _ => None,
        };
        if let Some(key) = move_key {
            let Some(target) = keyboard_move(Some(position), columns, count, key, rows) else {
                return glib::Propagation::Stop;
            };
            let Some(name) = self.name_at(target) else {
                return glib::Propagation::Stop;
            };
            // Set the explicit keyboard focus before the synchronous model
            // refresh reaches apply_selection; it is retained by name.
            self.cursor.borrow_mut().set(name.clone());
            match nav_mode(
                modifiers.contains(gdk::ModifierType::CONTROL_MASK),
                modifiers.contains(gdk::ModifierType::SHIFT_MASK),
            ) {
                NavMode::Plain => {
                    if let Some(process) = self.process.upgrade() {
                        process.file_click_tab(self.window, self.tab, ClickRequest::Plain(name));
                    }
                }
                NavMode::Extend => {
                    // Only a range operation needs the visible order. A plain
                    // arrow reads its target entry directly.
                    let order = self.listed_names();
                    if let Some(process) = self.process.upgrade() {
                        process.file_click_tab(
                            self.window,
                            self.tab,
                            ClickRequest::Shift { name, order },
                        );
                    }
                }
                NavMode::Focus => {}
            }
            self.scroll_to_item(target);
            self.grab_grid_focus();
            return glib::Propagation::Stop;
        }
        if grid_owns_enter(key, modifiers) {
            self.open_position(position);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    fn cursor_position(&self) -> Option<u32> {
        let name = self
            .cursor
            .borrow()
            .name()
            .map(std::ffi::OsStr::to_os_string)?;
        self.position_of_name(&name)
    }

    /// One list row's realised height, or the token's minimum before the first
    /// row is allocated.
    fn list_row_height(&self) -> f64 {
        list_row_bounds(&self.list_cells.borrow()[..], &self.list)
            .into_iter()
            .map(|(_, bounds)| f64::from(bounds.height()).max(1.0))
            .next()
            .unwrap_or_else(|| f64::from(scaled(DIR_ROW_H, self.scale.get())).max(1.0))
    }

    /// The realised row pitch. A selected multi-line label can make the first
    /// row taller; the distance between row tops is then the correct page step.
    fn measured_row_height(&self) -> f64 {
        let cells = self.cell_positions.borrow();
        let mut rows: Vec<(i32, f64)> = Vec::new();
        for (cell, _) in cells.iter() {
            if let Some(bounds) = cell.compute_bounds(&self.grid) {
                let top = bounds.y().round() as i32;
                if !rows.iter().any(|(candidate, _)| *candidate == top) {
                    rows.push((top, f64::from(bounds.height())));
                }
            }
        }
        rows.sort_by_key(|(top, _)| *top);
        if rows.len() >= 2 {
            (f64::from(rows[1].0 - rows[0].0)).max(1.0)
        } else {
            rows.first()
                .map(|(_, height)| (*height).max(1.0))
                .unwrap_or_else(|| f64::from(scaled(CELL_H, self.scale.get())).max(1.0))
        }
    }

    fn selected_position(&self) -> Option<u32> {
        let wanted = self.wanted.borrow();
        (0..self.selection.n_items()).find(|position| {
            self.name_at(*position).is_some_and(|name| {
                wanted
                    .iter()
                    .any(|candidate| candidate.as_os_str() == name.as_os_str())
            })
        })
    }

    /// The real number of columns in the visible grid. GTK exposes only the
    /// cap, so measure the realised first row; the arithmetic fallback is used
    /// only before GTK has allocated any cell.
    fn column_count(&self) -> u32 {
        let cells = self.cell_positions.borrow();
        let mut rows: Vec<(i32, Vec<i32>)> = Vec::new();
        for (cell, _) in cells.iter() {
            if let Some(bounds) = cell.compute_bounds(&self.grid) {
                let y = bounds.y().round() as i32;
                let x = bounds.x().round() as i32;
                if let Some((_, xs)) = rows.iter_mut().find(|(row, _)| *row == y) {
                    xs.push(x);
                } else {
                    rows.push((y, vec![x]));
                }
            }
        }
        let Some((_, xs)) = rows.into_iter().min_by_key(|(y, _)| *y) else {
            return max_columns(
                self.scroller.hadjustment().page_size() as i32,
                self.scale.get(),
            )
            .max(1) as u32;
        };
        let mut xs = xs;
        xs.sort_unstable();
        xs.dedup();
        (xs.len() as u32).max(1)
    }

    fn request_thumbnail(
        self: &Rc<Self>,
        info: &gio::FileInfo,
        cell: &gtk::Widget,
        item: &gtk::ListItem,
        scale: f64,
    ) {
        self.cancel_thumbnail_for(cell);
        if self.tab_admin() || self.archive.borrow().is_some() {
            return;
        }
        let Some(kind) = thumb_kind(info) else {
            return;
        };
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        let name = info.name().into_os_string();
        let path = folder.join(&name);
        let revision = revision_from_info(info);
        let device = f64::from(cell.scale_factor().max(1));
        let edge = (f64::from(scaled(ICON_GRID, scale)) * device)
            .round()
            .max(64.0) as i32;
        let target = core_preview::render_plan(edge, edge, 1.0).size;
        let key = ThumbKey {
            path: path.clone(),
            revision: revision.clone(),
            width: target.width,
            height: target.height,
            kind,
        };
        crate::log_verbose!(
            "thumb",
            "request {:?} {}x{} for {}",
            kind,
            target.width,
            target.height,
            path.display()
        );
        let Some(image) = cell.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        if let Some(texture) = thumbs::cached(&key) {
            image.set_paintable(Some(&texture));
            return;
        }
        let candidates = if kind == ThumbKind::Video {
            core_preview::thumbnail_candidates_unchecked(info)
        } else {
            Vec::new()
        };
        if kind == ThumbKind::Video && candidates.is_empty() {
            return;
        }
        let token = {
            let mut thumbnailer = self.thumbnails.borrow_mut();
            thumbnailer.request(key, path, candidates)
        };
        let Ok((token, _scheduled)) = token else {
            return;
        };
        self.thumb_bindings.borrow_mut().insert(
            token,
            ThumbBinding {
                cell: cell.downgrade(),
                item: item.downgrade(),
                name,
                revision,
            },
        );
        self.ensure_thumb_poll();
    }

    fn cancel_thumbnail_for(&self, cell: &gtk::Widget) {
        let mut remove = Vec::new();
        for (token, binding) in self.thumb_bindings.borrow().iter() {
            if binding
                .cell
                .upgrade()
                .is_some_and(|candidate| candidate == *cell)
            {
                remove.push(*token);
            }
        }
        for token in remove {
            self.thumbnails.borrow().cancel(token);
            self.thumb_bindings.borrow_mut().remove(&token);
        }
    }

    fn cancel_all_thumbnails(&self) {
        let mut tokens: Vec<u64> = self.thumb_bindings.borrow().keys().copied().collect();
        tokens.extend(self.list_thumb_bindings.borrow().keys().copied());
        for token in tokens {
            self.thumbnails.borrow().cancel(token);
        }
        self.thumb_bindings.borrow_mut().clear();
        self.list_thumb_bindings.borrow_mut().clear();
    }

    fn ensure_thumb_poll(self: &Rc<Self>) {
        if self.thumb_poll.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(Duration::from_millis(THUMB_POLL_MS), move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            view.poll_thumbnails()
        });
        *self.thumb_poll.borrow_mut() = Some(source);
    }

    fn finish_grid_thumbnail(&self, event: crate::thumbs::ThumbEvent, binding: ThumbBinding) {
        if event.key.revision != binding.revision {
            return;
        }
        let Some(item) = binding.item.upgrade() else {
            return;
        };
        let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
            return;
        };
        if !thumbnail_binding_matches(
            binding.name.as_os_str(),
            &binding.revision,
            info.name().as_os_str(),
            &revision_from_info(&info),
        ) {
            return;
        }
        let Some(cell) = binding.cell.upgrade() else {
            return;
        };
        let Some(image) = cell.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        if let Some(failure) = &event.failure {
            crate::log_verbose!("thumb", "no thumbnail for {:?}: {failure}", binding.name);
        }
        if let Some(image_data) = event.image {
            let key = event.key.clone();
            thumbs::insert(key.clone(), &image_data);
            if let Some(texture) = thumbs::cached(&key) {
                image.set_paintable(Some(&texture));
            }
        }
    }

    fn finish_list_thumbnail(&self, event: crate::thumbs::ThumbEvent, binding: ListThumbBinding) {
        if event.key.revision != binding.revision {
            return;
        }
        let Some(item) = binding.item.upgrade() else {
            return;
        };
        let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
            return;
        };
        if !thumbnail_binding_matches(
            binding.name.as_os_str(),
            &binding.revision,
            info.name().as_os_str(),
            &revision_from_info(&info),
        ) {
            return;
        }
        let Some(image) = binding.image.upgrade() else {
            return;
        };
        if let Some(image_data) = event.image {
            let key = event.key.clone();
            thumbs::insert(key.clone(), &image_data);
            if let Some(texture) = thumbs::cached(&key) {
                image.set_paintable(Some(&texture));
            }
        }
    }

    fn poll_thumbnails(self: &Rc<Self>) -> glib::ControlFlow {
        while let Some(event) = self.thumbnails.borrow().try_next() {
            let binding = self.thumb_bindings.borrow_mut().remove(&event.token);
            if let Some(binding) = binding {
                self.finish_grid_thumbnail(event, binding);
                continue;
            }
            let binding = self.list_thumb_bindings.borrow_mut().remove(&event.token);
            if let Some(binding) = binding {
                self.finish_list_thumbnail(event, binding);
            }
        }
        // Queue pressure is temporary: retry visible deferred demand whenever
        // a poll runs, without requiring an unbind/rebind. Pending work is the
        // live/deferred token state, not a separately decremented counter.
        self.thumbnails.borrow().retry_deferred();
        if self.thumbnails.borrow().has_work() {
            glib::ControlFlow::Continue
        } else {
            // A stopped worker or a cancelled batch cannot leave the view
            // polling forever. Any leftover binding has no live token.
            self.thumb_bindings.borrow_mut().clear();
            *self.thumb_poll.borrow_mut() = None;
            glib::ControlFlow::Break
        }
    }

    fn map_cell(&self, cell: &gtk::Widget, position: u32) {
        let mut cells = self.cell_positions.borrow_mut();
        if let Some((_, slot)) = cells.iter_mut().find(|(candidate, _)| candidate == cell) {
            *slot = position;
        } else {
            cells.push((cell.clone(), position));
        }
    }
}

impl Drop for FolderView {
    fn drop(&mut self) {
        if let Some(id) = self.icon_watch.take() {
            file_icon::disconnect_changed(id);
        }
        if let Some(active) = self.size_active.get_mut().take()
            && let Some(started) = &active.started
        {
            self.size_service.cancel(started);
        }
    }
}

fn pointer_in_body(body: &gtk::Overlay, event: Option<&gdk::Event>) -> Option<(f64, f64)> {
    let (sx, sy) = event?.position()?;
    let transform = body
        .native()
        .map(|native| native.surface_transform())
        .unwrap_or((0.0, 0.0));
    let root = body.root()?;
    let bounds = body.compute_bounds(&root)?;
    Some((
        sx - transform.0 - f64::from(bounds.x()),
        sy - transform.1 - f64::from(bounds.y()),
    ))
}

fn modified_text(info: &gio::FileInfo) -> String {
    info.modification_date_time()
        .and_then(|date| date.format("%Y-%m-%d %H:%M").ok())
        .map(|date| date.to_string())
        .unwrap_or_else(|| "Unavailable".to_string())
}

fn result_label(result: &fm_core::folder_size::ScanResult) -> &'static str {
    use fm_core::folder_size::{RootState, ScanResult};
    match result {
        ScanResult::Sized(size) if size.is_partial() => "partial",
        ScanResult::Sized(_) => "complete",
        ScanResult::Cancelled => "cancelled",
        ScanResult::Unavailable(RootState::Remote) => "remote",
        ScanResult::Unavailable(RootState::Symlink) => "symlink root",
        ScanResult::Unavailable(_) => "unavailable",
    }
}

fn grid_owns_enter(key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
    // The grid handles keys in capture. Modified Enter must continue to the
    // window's configured shortcuts, including Alt+Enter for Properties.
    let keyboard_modifiers = gdk::ModifierType::SHIFT_MASK
        | gdk::ModifierType::CONTROL_MASK
        | gdk::ModifierType::ALT_MASK
        | gdk::ModifierType::SUPER_MASK
        | gdk::ModifierType::HYPER_MASK
        | gdk::ModifierType::META_MASK;
    matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
        && !modifiers.intersects(keyboard_modifiers)
}

fn label_mode(selected: bool) -> (i32, gtk::pango::EllipsizeMode) {
    if selected {
        (0, gtk::pango::EllipsizeMode::None)
    } else {
        (3, gtk::pango::EllipsizeMode::End)
    }
}

/// A recycled GTK cell may be rebound to A then B while A's thumbnail is still
/// in flight. Apply a result only when both the exact name and revision still
/// match the binding that requested it.
fn thumbnail_binding_matches(
    binding_name: &std::ffi::OsStr,
    binding_revision: &FileRevision,
    current_name: &std::ffi::OsStr,
    current_revision: &FileRevision,
) -> bool {
    binding_name == current_name && binding_revision == current_revision
}

fn make_cell(scale: f64) -> gtk::Box {
    let cell = gtk::Box::new(gtk::Orientation::Vertical, 0);
    cell.add_css_class("gl-cell");
    cell.set_size_request(scaled(CELL_W, scale), -1);
    let icon = gtk::Image::new();
    let label = gtk::Label::new(None);
    label.set_justify(gtk::Justification::Center);
    label.set_wrap(true);
    // WordChar wraps ordinary names at word boundaries and still breaks a
    // long unbroken run. The width belongs to the cell; no character-count
    // truncation hides an ordinary name (Kyle, Nov 3).
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_lines(3);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    // One character is a width floor, not a text limit: the label is
    // allocated the cell's width and wraps/ellipsizes there, so a long
    // unbroken name cannot widen the grid column or hide ordinary names.
    label.set_width_chars(1);
    label.set_max_width_chars(1);
    cell.append(&icon);
    cell.append(&label);
    cell
}

/// One list cell. Every column gets the same outer box, so the row's click,
/// drag and context gestures never depend on which column the pointer is in.
fn make_list_cell(by: SortBy, scale: f64) -> gtk::Box {
    let cell = gtk::Box::new(gtk::Orientation::Horizontal, scaled(GAP_S, scale));
    cell.add_css_class("gl-list-cell");
    let text_align = if by == SortBy::Size {
        gtk::Align::End
    } else {
        gtk::Align::Start
    };
    if by == SortBy::Name {
        let image = gtk::Image::new();
        image.add_css_class("gl-list-icon");
        image.set_pixel_size(scaled(ICON_ROW, scale));
        let label = gtk::Label::new(None);
        label.add_css_class("gl-list-name");
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        // One character is a width floor, not a text limit; the column's
        // expand gives the label the rest of the row.
        label.set_width_chars(1);
        cell.append(&image);
        cell.append(&label);
    } else {
        let label = gtk::Label::new(None);
        label.add_css_class("gl-list-meta");
        label.set_xalign(if by == SortBy::Size { 1.0 } else { 0.0 });
        label.set_halign(text_align);
        label.set_hexpand(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_width_chars(1);
        cell.append(&label);
    }
    cell
}

/// The `index`th title widget in a column view's header row.
fn nth_header_title(header: &impl IsA<gtk::Widget>, index: usize) -> Option<gtk::Widget> {
    let mut child = header.first_child();
    for _ in 0..index {
        child = child?.next_sibling();
    }
    child
}

/// One realised row's union rectangle: every column's cell for the same
/// position, widened to the whole row.
fn list_row_bounds(
    cells: &[(gtk::Widget, u32)],
    origin: &impl IsA<gtk::Widget>,
) -> Vec<(u32, graphene::Rect)> {
    let mut rows: Vec<(u32, graphene::Rect)> = Vec::new();
    for (widget, position) in cells {
        let Some(bounds) = widget.compute_bounds(origin) else {
            continue;
        };
        if let Some((_, row)) = rows.iter_mut().find(|(row, _)| row == position) {
            let left = row.x().min(bounds.x());
            let right = (row.x() + row.width()).max(bounds.x() + bounds.width());
            let top = row.y().min(bounds.y());
            let bottom = (row.y() + row.height()).max(bounds.y() + bounds.height());
            *row = graphene::Rect::new(left, top, right - left, bottom - top);
        } else {
            rows.push((*position, bounds));
        }
    }
    rows
}

fn set_list_text(cell: &gtk::Box, text: &str) {
    if let Some(label) = cell.first_child().and_downcast::<gtk::Label>() {
        label.set_text(text);
        label.update_property(&[gtk::accessible::Property::Label(text)]);
    }
}

/// The cached folder-size total for a directory row, if the size tooltip's
/// service already walked it. The list never starts a walk of its own.
fn folder_cached_bytes(view: &FolderView, info: &gio::FileInfo) -> Option<u64> {
    if info.file_type() != gio::FileType::Directory {
        return None;
    }
    let folder = view.current.borrow().clone()?;
    let mut path = folder.join(info.name());
    if !path.is_absolute() {
        path = std::path::absolute(&path).unwrap_or(path);
    }
    let identity = RootIdentity {
        path,
        device: u64::from(info.attribute_uint32("unix::device")),
        inode: info.attribute_uint64("unix::inode"),
        modified_sec: info.attribute_uint64("time::modified") as i64,
        modified_nsec: (info.attribute_uint32("time::modified-usec") as i64) * 1_000,
    };
    view.size_service
        .cached_size(&identity)
        .map(|size| size.totals.contents_bytes)
}

fn show_type_icon(image: &gtk::Image, info: &gio::FileInfo) {
    image.set_paintable(None::<&gdk::Paintable>);
    if info.file_type() == gio::FileType::SymbolicLink {
        image.set_icon_name(Some("emblem-symbolic-link-symbolic"));
        return;
    }
    match file_icon::for_file_info(info) {
        FileIcon::Folder => image.set_paintable(Some(&icons::svg(MockupIcon::Folder))),
        FileIcon::App(icon) => image.set_from_gicon(&icon),
        FileIcon::Placeholder => image.set_icon_name(Some("text-x-generic")),
    }
}

/// The creation time the listing asked for, in Unix seconds. A filesystem
/// that records none leaves the attribute unset; that is `None`, not zero.
fn created_seconds(info: &gio::FileInfo) -> Option<i64> {
    info.has_attribute("time::created")
        .then(|| info.attribute_uint64("time::created") as i64)
}

fn revision_from_info(info: &gio::FileInfo) -> FileRevision {
    FileRevision {
        device: u64::from(info.attribute_uint32("unix::device")),
        inode: info.attribute_uint64("unix::inode"),
        size: info.size().max(0) as u64,
        modified_sec: info.attribute_uint64("time::modified") as i64,
        modified_nsec: (info.attribute_uint32("time::modified-usec") as i64) * 1_000,
        changed_sec: 0,
        changed_nsec: 0,
        etag: info
            .attribute_string("etag::value")
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty()),
    }
}

fn thumb_kind(info: &gio::FileInfo) -> Option<ThumbKind> {
    if info.file_type() == gio::FileType::Directory {
        return None;
    }
    let mime = info.content_type().unwrap_or_default();
    if mime == "application/pdf" {
        return Some(ThumbKind::Pdf);
    }
    if mime.starts_with("image/") {
        return Some(ThumbKind::Image);
    }
    if mime.starts_with("video/") {
        return Some(ThumbKind::Video);
    }
    let extension = info
        .name()
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())?;
    if extension == "pdf" {
        Some(ThumbKind::Pdf)
    } else if matches!(
        extension.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "ico" | "avif" | "jxl"
    ) {
        Some(ThumbKind::Image)
    } else if matches!(
        extension.as_str(),
        "mp4" | "m4v" | "webm" | "mkv" | "mov" | "avi" | "ogv" | "ogg"
    ) {
        Some(ThumbKind::Video)
    } else {
        None
    }
}

fn details_for(info: &gio::FileInfo) -> String {
    let folder = info.file_type() == gio::FileType::Directory;
    let kind = if folder {
        "Folder".to_string()
    } else {
        info.content_type()
            .map(|mime| mime.to_string())
            .unwrap_or_else(|| "File".to_string())
    };
    let modified = info
        .modification_date_time()
        .and_then(|date| date.format("%Y-%m-%d %H:%M").ok())
        .map(|date| date.to_string());
    let mut details = if folder {
        format!(
            "{}\nType: Folder\nSize: Folder\nModified: {}",
            info.display_name(),
            modified.as_deref().unwrap_or("Unavailable")
        )
    } else {
        let size = (info.size() >= 0).then_some(info.size() as u64);
        details_text(&info.display_name(), &kind, size, modified.as_deref())
    };
    if let Some(warning) = info.attribute_string("gimbal::archive-warning") {
        details.push('\n');
        details.push_str(&warning);
    }
    details
}

fn compare_objects(a: &glib::Object, b: &glib::Object, rule: SortRule) -> gtk::Ordering {
    let (Some(a), Some(b)) = (
        a.downcast_ref::<gio::FileInfo>(),
        b.downcast_ref::<gio::FileInfo>(),
    ) else {
        return gtk::Ordering::Equal;
    };
    let a_name = a.display_name();
    let b_name = b.display_name();
    // Read only the attribute the current sort needs: the listing asks for no
    // others, and GIO logs a critical for a missing one.
    let a_kind = match rule.by {
        SortBy::Type => a.content_type().unwrap_or_default(),
        _ => glib::GString::default(),
    };
    let b_kind = match rule.by {
        SortBy::Type => b.content_type().unwrap_or_default(),
        _ => glib::GString::default(),
    };
    let a_key = sort::EntryKey {
        name: a_name.as_str(),
        is_dir: a.file_type() == gio::FileType::Directory,
        modified: if rule.by == SortBy::Modified {
            a.modification_date_time()
                .map(|date| date.to_unix())
                .unwrap_or(0)
        } else {
            0
        },
        size: if rule.by == SortBy::Size { a.size() } else { 0 },
        kind: a_kind.as_str(),
        created: created_seconds(a),
    };
    let b_key = sort::EntryKey {
        name: b_name.as_str(),
        is_dir: b.file_type() == gio::FileType::Directory,
        modified: if rule.by == SortBy::Modified {
            b.modification_date_time()
                .map(|date| date.to_unix())
                .unwrap_or(0)
        } else {
            0
        },
        size: if rule.by == SortBy::Size { b.size() } else { 0 },
        kind: b_kind.as_str(),
        created: created_seconds(b),
    };
    match sort::compare(&a_key, &b_key, rule) {
        std::cmp::Ordering::Less => gtk::Ordering::Smaller,
        std::cmp::Ordering::Equal => gtk::Ordering::Equal,
        std::cmp::Ordering::Greater => gtk::Ordering::Larger,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_disagrees_only_when_a_changed_name_differs_from_the_disk() {
        // Renamed away but still listed: the stalled-queue case.
        assert!(listing_disagrees(&[(true, false), (false, true)]));
        assert!(listing_disagrees(&[(true, false)]));
        assert!(listing_disagrees(&[(false, true)]));
        // A short-lived file that is gone and unlisted, and a listed file that
        // exists: both agree.
        assert!(!listing_disagrees(&[(false, false), (true, true)]));
        assert!(!listing_disagrees(&[]));
    }

    #[test]
    fn modified_enter_reaches_the_window_shortcuts() {
        for key in [gdk::Key::Return, gdk::Key::KP_Enter] {
            assert!(grid_owns_enter(key, gdk::ModifierType::empty()));
            assert!(grid_owns_enter(key, gdk::ModifierType::LOCK_MASK));
            assert!(!grid_owns_enter(key, gdk::ModifierType::ALT_MASK));
            assert!(!grid_owns_enter(key, gdk::ModifierType::CONTROL_MASK));
            assert!(!grid_owns_enter(key, gdk::ModifierType::SHIFT_MASK));
        }
    }

    #[test]
    fn the_column_cap_follows_the_viewport_and_never_is_g_maxuint() {
        assert_eq!(max_columns(1544, 1.0), 13);
        assert_eq!(max_columns(695, 1.0), 6);
        assert_eq!(max_columns(0, 1.0), 2);
        assert!(max_columns(1544, 0.5) >= 2 * 11);
        assert!(max_columns(100_000, 1.0) <= 64);
    }

    #[test]
    fn selected_names_get_more_lines_and_a_recycled_binding_rejects_old_data() {
        assert_eq!(label_mode(true), (0, gtk::pango::EllipsizeMode::None));
        assert_eq!(label_mode(false), (3, gtk::pango::EllipsizeMode::End));

        let revision = FileRevision {
            device: 1,
            inode: 2,
            size: 3,
            modified_sec: 4,
            modified_nsec: 0,
            changed_sec: 0,
            changed_nsec: 0,
            etag: None,
        };
        assert!(thumbnail_binding_matches(
            std::ffi::OsStr::new("a.png"),
            &revision,
            std::ffi::OsStr::new("a.png"),
            &revision
        ));
        assert!(!thumbnail_binding_matches(
            std::ffi::OsStr::new("a.png"),
            &revision,
            std::ffi::OsStr::new("b.png"),
            &revision
        ));
        let mut newer = revision.clone();
        newer.size = 4;
        assert!(!thumbnail_binding_matches(
            std::ffi::OsStr::new("a.png"),
            &revision,
            std::ffi::OsStr::new("a.png"),
            &newer
        ));
    }

    struct QuietClipboard;

    impl crate::fileops::clipboard::Reader for QuietClipboard {
        fn read(
            &self,
            _display: Option<&gdk::Display>,
            done: Box<dyn FnOnce(Result<crate::fileops::clipboard::ClipboardPayload, String>)>,
        ) {
            done(Err("no clipboard in this test".to_string()));
        }
    }

    fn pump(millis: u64) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_millis(millis);
        while Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gimbal-p2ba-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch folder");
        path
    }

    /// P2at/P2as' shape: a real GTK process with its own scratch XDG dirs.
    #[test]
    fn real_list_view_shows_rows_and_a_size_header_click_writes_the_sort() {
        let scratch = scratch_dir("list-outer");
        let config = scratch.join("config");
        let state = scratch.join("state");
        let data = scratch.join("data");
        std::fs::create_dir_all(&config).expect("scratch config");
        std::fs::create_dir_all(&state).expect("scratch state");
        std::fs::create_dir_all(&data).expect("scratch data");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "folder::view::tests::real_list_view_shows_rows_and_a_size_header_click_writes_the_sort_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .output()
            .expect("the real list-view regression");
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            output.status.success(),
            "the real list-view regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the inner regression did not run"
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess list-view regression"]
    fn real_list_view_shows_rows_and_a_size_header_click_writes_the_sort_inner() {
        gtk::init().expect("the list regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let scratch = scratch_dir("list-inner");
        let home = scratch.join("home");
        let folder = scratch.join("folder");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("a.txt"), b"short").expect("a");
        std::fs::write(folder.join("b.txt"), b"a little longer").expect("b");
        std::fs::write(folder.join("c.txt"), b"the longest one of all").expect("c");
        std::fs::create_dir_all(folder.join("folder")).expect("subfolder");

        let process = Process::headless(scratch.join("config.toml"), home, Rc::new(QuietClipboard));
        let window_id = process.seed_window(folder.clone());
        let status = StatusLine::new();
        let view = FolderView::new(&process, window_id, status, 1.0, None, None);
        let window = gtk::Window::new();
        window.set_default_size(1000, 700);
        window.set_child(Some(view.widget()));
        window.present();
        view.set_folder(
            &folder,
            SortRule {
                by: SortBy::Name,
                order: SortOrder::Ascending,
                folders_first: true,
            },
            None,
            false,
            false,
        );
        view.set_view_mode(ViewMode::List);
        pump(700);

        let names: Vec<String> = view
            .listed_names()
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            ["folder", "a.txt", "b.txt", "c.txt"],
            "the list shows the folder's rows in the sorted order"
        );
        assert!(
            !view.list_cells.borrow().is_empty(),
            "the ColumnView realised rows"
        );
        assert_eq!(
            view.stack.visible_child_name().as_deref(),
            Some("list"),
            "the list page is the visible presenter"
        );
        let header = view.list.first_child().expect("the column header");
        assert!(
            header.first_child().is_some(),
            "the header carries the five column titles"
        );
        let sort_icon = |index: usize| -> gtk::Widget {
            let mut title = header.first_child().expect("a column title");
            for _ in 0..index {
                title = title.next_sibling().expect("the next column title");
            }
            title
                .first_child()
                .expect("the title box")
                .last_child()
                .expect("the sort indicator")
        };
        assert!(
            sort_icon(0).has_css_class("ascending"),
            "the Name header starts with GTK's ascending arrow"
        );
        assert_eq!(
            gtk::prelude::ScrollableExt::vadjustment(&view.list)
                .expect("the column view's adjustment"),
            view.list_scroller.vadjustment(),
            "the column view scrolls through its own scroller"
        );

        view.sort_from_header(SortBy::Size);
        pump(200);
        {
            let config = process.config.borrow();
            assert_eq!(config.config().sort.by, SortBy::Size);
            assert_eq!(config.config().sort.order, SortOrder::Ascending);
        }
        assert_eq!(
            view.listed_names(),
            [
                OsString::from("folder"),
                OsString::from("a.txt"),
                OsString::from("b.txt"),
                OsString::from("c.txt")
            ],
            "folders first, then smallest to largest"
        );
        assert!(
            sort_icon(1).has_css_class("ascending"),
            "the Size header shows the arrow after its click"
        );
        assert!(
            sort_icon(0).has_css_class("unsorted"),
            "the Name header is no longer the sorted one"
        );
        view.sort_from_header(SortBy::Size);
        pump(200);
        {
            let config = process.config.borrow();
            assert_eq!(config.config().sort.order, SortOrder::Descending);
            assert_eq!(config.config().sort.by, SortBy::Size);
        }
        assert_eq!(
            view.listed_names(),
            [
                OsString::from("folder"),
                OsString::from("c.txt"),
                OsString::from("b.txt"),
                OsString::from("a.txt")
            ],
            "the second click reverses, and the folder stays first"
        );
        assert_eq!(
            view.list_columns.borrow()[1].0,
            SortBy::Size,
            "the Size column is the second header"
        );

        window.destroy();
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn pump_until(mut done: impl FnMut() -> bool, millis: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(millis);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            pump(20);
        }
        done()
    }

    /// P2at/P2ba's shape: a real GTK process with scratch XDG dirs. It builds
    /// a zip and a tar.gz with A1's own create, then opens each through-path.
    #[test]
    fn real_archive_view_lists_zip_and_tar_gz_in_grid_and_list() {
        let scratch = scratch_dir("archive-outer");
        let config = scratch.join("config");
        let state = scratch.join("state");
        let data = scratch.join("data");
        std::fs::create_dir_all(&config).expect("scratch config");
        std::fs::create_dir_all(&state).expect("scratch state");
        std::fs::create_dir_all(&data).expect("scratch data");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "folder::view::tests::real_archive_view_lists_zip_and_tar_gz_in_grid_and_list_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .output()
            .expect("the real archive-view regression");
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            output.status.success(),
            "the real archive-view regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the inner archive regression did not run"
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess archive-view regression"]
    fn real_archive_view_lists_zip_and_tar_gz_in_grid_and_list_inner() {
        use fm_core::archive::{ArchiveKind, CreateOptions};

        gtk::init().expect("the archive regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let scratch = scratch_dir("archive-inner");
        let home = scratch.join("home");
        let source = scratch.join("source");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(source.join("docs/2024")).expect("source folders");
        std::fs::write(source.join("a.txt"), b"short").expect("a");
        std::fs::write(source.join("b.txt"), b"a little longer").expect("b");
        std::fs::write(source.join(".hidden.txt"), b"hidden").expect("hidden");
        std::fs::write(source.join("docs/2024/c.txt"), b"nested").expect("c");
        std::fs::write(source.join("docs/.hidden-doc"), b"hidden doc").expect("hidden doc");
        let sources = [
            source.join("a.txt"),
            source.join("b.txt"),
            source.join(".hidden.txt"),
            source.join("docs"),
        ];
        let zip = scratch.join("sample.zip");
        let tar = scratch.join("sample.tar.gz");
        for (kind, dest) in [(ArchiveKind::Zip, &zip), (ArchiveKind::TarGz, &tar)] {
            fm_core::archive::create(
                kind,
                &sources,
                &source,
                dest,
                CreateOptions::default(),
                &|| false,
                &mut |_| {},
            )
            .expect("scratch archive");
        }

        let process = Process::headless(scratch.join("config.toml"), home, Rc::new(QuietClipboard));
        let window_id = process.seed_window(zip.clone());
        let status = StatusLine::new();
        let view = FolderView::new(&process, window_id, status, 1.0, None, None);
        let window = gtk::Window::new();
        window.set_default_size(1000, 700);
        window.set_child(Some(view.widget()));
        window.present();

        let rule = SortRule {
            by: SortBy::Name,
            order: SortOrder::Ascending,
            folders_first: true,
        };
        view.set_folder(&zip, rule, None, false, false);
        assert!(
            pump_until(
                || !view.listed_names().is_empty() && view.loaded.get(),
                3000
            ),
            "the zip listed: {:?}",
            view.listed_names()
        );
        assert_eq!(
            view.listed_names(),
            [
                OsString::from("docs"),
                OsString::from("a.txt"),
                OsString::from("b.txt")
            ],
            "the zip's grid rows are folders-first by name, hidden files excluded"
        );
        assert!(
            !view.cell_positions.borrow().is_empty(),
            "the grid cells realised"
        );
        assert!(!view.error_box.is_visible(), "no error state");

        view.set_show_hidden(true);
        pump(150);
        assert_eq!(
            view.listed_names(),
            [
                OsString::from("docs"),
                OsString::from(".hidden.txt"),
                OsString::from("a.txt"),
                OsString::from("b.txt")
            ],
            "Show hidden files reaches archive rows"
        );
        view.set_show_hidden(false);
        pump(100);

        view.set_view_mode(ViewMode::List);
        pump(150);
        assert_eq!(
            view.listed_names(),
            [
                OsString::from("docs"),
                OsString::from("a.txt"),
                OsString::from("b.txt")
            ],
            "the list presenter shows the same archive rows"
        );
        assert!(
            !view.list_cells.borrow().is_empty(),
            "the ColumnView realised archive rows"
        );
        assert_eq!(
            view.stack.visible_child_name().as_deref(),
            Some("list"),
            "the list page is visible"
        );

        view.set_folder(&zip.join("docs"), rule, None, false, false);
        assert!(
            pump_until(|| view.listed_names() == [OsString::from("2024")], 2000),
            "the folder inside the zip listed: {:?}",
            view.listed_names()
        );
        process.nav_go_path(window_id, zip.join("docs"));

        // Up inside the archive, then Up from its root. The model is the
        // workspace's, so the second lands beside the archive with it selected.
        assert!(
            matches!(
                process.dispatch_with_outcome(
                    window_id,
                    fm_core::command::Caller::Ui,
                    &fm_core::command::Invocation::new("nav.up", Vec::new()),
                ),
                fm_core::command::Outcome::Done
            ),
            "Up from docs"
        );
        assert!(
            matches!(
                process.dispatch_with_outcome(
                    window_id,
                    fm_core::command::Caller::Ui,
                    &fm_core::command::Invocation::new("nav.up", Vec::new()),
                ),
                fm_core::command::Outcome::Done
            ),
            "Up from the zip root"
        );
        let tab = process
            .window_snapshot(window_id)
            .and_then(|window| window.tab(window.focused_tab).cloned())
            .expect("the focused tab");
        assert_eq!(tab.folder, scratch);
        assert!(
            tab.selection.names.contains(&OsString::from("sample.zip")),
            "Up from the archive root selects the archive: {:?}",
            tab.selection.names
        );

        view.set_folder(&tar, rule, None, false, false);
        assert!(
            pump_until(
                || !view.listed_names().is_empty() && view.loaded.get(),
                3000
            ),
            "the tar.gz listed"
        );
        assert_eq!(
            view.listed_names(),
            [
                OsString::from("docs"),
                OsString::from("a.txt"),
                OsString::from("b.txt")
            ],
            "the tar.gz lists with the same rows"
        );

        // A damaged archive shows the view's error state, never a panic, and
        // the tab keeps its Back action.
        let damaged = scratch.join("damaged.zip");
        std::fs::write(&damaged, b"PK\x03\x04this is not a real zip").expect("damaged");
        view.set_folder(&damaged, rule, None, false, false);
        assert!(
            pump_until(|| view.error_back.is_visible(), 3000),
            "the damaged archive reached the error state"
        );
        assert!(
            !view.error.text().is_empty(),
            "the error sentence is visible"
        );

        // A drag out of an archive now offers `text/uri-list` under the cap,
        // so another application can take the copies the provider makes. It
        // still offers Gimbal's private type and value for a drop back inside.
        let index = fm_core::archive::list(&zip, &ReadOptions::default(), &|| false)
            .expect("the zip's index");
        let export = crate::archive_export::ArchiveExport::new(
            zip.clone(),
            Some(&index),
            &[zip.join("a.txt")],
            false,
            Rc::downgrade(&process),
            window_id,
        )
        .expect("archive content");
        let content: &gdk::ContentProvider = export.upcast_ref();
        let mimes: Vec<String> = content
            .formats()
            .mime_types()
            .iter()
            .map(|mime| mime.to_string())
            .collect();
        assert!(
            mimes
                .iter()
                .any(|mime| mime == crate::fileops::clipboard::ARCHIVE_ENTRIES),
            "{mimes:?}"
        );
        assert!(
            mimes.iter().any(|mime| mime == "text/uri-list"),
            "under the cap another app is offered the file list: {mimes:?}"
        );
        assert!(
            !export.over_cap(),
            "the small test archive is under the cap"
        );

        window.destroy();
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
