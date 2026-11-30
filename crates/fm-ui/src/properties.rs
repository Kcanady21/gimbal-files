// SPDX-License-Identifier: GPL-3.0-or-later
//! The Properties window.
//!
//! One transient window per invocation, built like P2aa's Open With chooser:
//! a plain `gtk::Window` with the shared look class, theme colours, token
//! sizes and Escape to close. GIO reads the metadata through the tab's scope;
//! folder totals come from the existing recursive walker in `fm_core`.

use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use adw::prelude::*;
use fm_core::admin::{Scope, gfile};
use fm_core::archive::{ArchiveIndex, ReadOptions};
use fm_core::folder_size::{
    DirReader, EntryKind, EntryMeta, NativeSource, RootIdentity, RootProbe, RootState, ScanPolicy,
    ScanResult, ScanSource, SystemClock, probe_native, scan_with_root,
};
use fm_core::properties::{self, SummaryItem};
use gtk::{gdk, gio, glib};

use crate::folder::archive::{
    ArchiveEntryFacts, ArchiveMultiFacts, ArchiveSummaryFacts, CacheKey, entry_at, entry_facts,
    multi_facts, summary_facts,
};

use crate::file_icon::{self, FileIcon};
use crate::frame::WindowUi;
use crate::look::icons::{self, MockupIcon};
use crate::look::tokens::{GAP_M, GAP_S, SEARCH_W, scaled};

const INFO_ATTRIBUTES: &str = "standard::name,standard::display-name,standard::type,standard::size,standard::content-type,standard::is-symlink,standard::symlink-target,owner::user,owner::group,unix::uid,unix::gid,unix::mode,time::created,time::access,time::modified";

const SIZE_ATTRIBUTES: &str = "filesystem::free,filesystem::size";

const LIST_ATTRIBUTES: &str = "standard::name,standard::type,standard::size,standard::is-symlink,unix::device,unix::inode,unix::mode,unix::nlink,unix::blocks,time::modified,time::modified-usec";

/// One item's read-only facts, as GIO reported them in the tab's scope.
struct Facts {
    path: PathBuf,
    name: String,
    is_dir: bool,
    is_file: bool,
    symlink: Option<String>,
    broken_link: bool,
    content_type: String,
    type_description: String,
    size: u64,
    mode: u32,
    owner: String,
    group: String,
    created: Option<i64>,
    modified: Option<i64>,
    accessed: Option<i64>,
}

impl Facts {
    fn read(path: &Path, scope: Scope) -> Self {
        // Follow the link for the target's ordinary facts. A broken link has
        // no followed info, so the second lstat result stands in and the row
        // marks the target as broken.
        let followed = query(path, scope, gio::FileQueryInfoFlags::NONE);
        let link_info = query(path, scope, gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS);
        let info = followed.as_ref().or(link_info.as_ref());
        let symlink = link_info
            .as_ref()
            .filter(|info| info.file_type() == gio::FileType::SymbolicLink)
            .and_then(|info| info.symlink_target())
            .map(|target| target.to_string_lossy().into_owned());
        // GIO does not fail a followed query on a broken link: it falls back to
        // the link's own info, still typed SymbolicLink. So the link is broken
        // when following it still yields a link (or nothing at all).
        let broken_link = symlink.is_some()
            && followed
                .as_ref()
                .is_none_or(|info| info.file_type() == gio::FileType::SymbolicLink);

        let file_type = info.map(gio::FileInfo::file_type);
        let is_dir = file_type == Some(gio::FileType::Directory);
        let is_file = file_type == Some(gio::FileType::Regular);
        let size = info
            .map(|info| u64::try_from(info.size()).unwrap_or(0))
            .unwrap_or(0);

        let queried = info
            .and_then(gio::FileInfo::content_type)
            .map(|content_type| content_type.to_string())
            .unwrap_or_else(|| gio::content_type_guess(Some(path), None).0.to_string());
        let by_name = gio::content_type_guess(Some(path), None).0.to_string();
        let content_type = fm_core::admin::lookup_type(&queried, &by_name).to_string();
        let description = gio::content_type_get_description(&content_type).to_string();
        let type_description = if description.is_empty() {
            if content_type.is_empty() {
                properties::UNKNOWN.to_string()
            } else {
                content_type.clone()
            }
        } else {
            description
        };

        Self {
            path: path.to_path_buf(),
            name: info
                .map(|info| info.display_name().to_string())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| properties::display_name(path)),
            is_dir,
            is_file,
            symlink,
            broken_link,
            content_type,
            type_description,
            size,
            mode: info.map_or(0, |info| info.attribute_uint32("unix::mode") & 0o7777),
            owner: owner_or_id(info, "owner::user", "unix::uid"),
            group: owner_or_id(info, "owner::group", "unix::gid"),
            created: time_attribute(info, "time::created"),
            modified: time_attribute(info, "time::modified"),
            accessed: time_attribute(info, "time::access"),
        }
    }
}

fn query(path: &Path, scope: Scope, flags: gio::FileQueryInfoFlags) -> Option<gio::FileInfo> {
    gfile(path, scope)
        .query_info(INFO_ATTRIBUTES, flags, None::<&gio::Cancellable>)
        .ok()
}

fn owner_or_id(info: Option<&gio::FileInfo>, attribute: &str, id_attribute: &str) -> String {
    if let Some(name) = info
        .and_then(|info| info.attribute_string(attribute))
        .filter(|name| !name.is_empty())
    {
        return name.to_string();
    }
    match info {
        Some(info) if info.has_attribute(id_attribute) => {
            info.attribute_uint32(id_attribute).to_string()
        }
        _ => properties::UNKNOWN.to_string(),
    }
}

fn time_attribute(info: Option<&gio::FileInfo>, attribute: &str) -> Option<i64> {
    let info = info.filter(|info| info.has_attribute(attribute))?;
    Some(i64::try_from(info.attribute_uint64(attribute)).unwrap_or(i64::MAX))
}

fn new_window(parent: &gtk::Window, scale: f64) -> gtk::Window {
    let window = gtk::Window::builder()
        .title("Properties")
        .transient_for(parent)
        .destroy_with_parent(true)
        .build();
    window.add_css_class("gimbal-look");
    window.add_css_class("gl-properties");
    window.set_default_size(scaled(SEARCH_W, scale), -1);
    window
}

fn escape_closes(window: &gtk::Window) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let window_keys = window.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            window_keys.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(keys);
}

fn properties_root() -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.add_css_class("gl-properties-root");
    root
}

fn rule() -> gtk::Box {
    let rule = gtk::Box::new(gtk::Orientation::Vertical, 0);
    rule.add_css_class("gl-rule");
    rule
}

fn properties_grid(scale: f64) -> gtk::Grid {
    let grid = gtk::Grid::builder()
        .column_spacing(scaled(GAP_M, scale))
        .row_spacing(scaled(GAP_S, scale))
        .margin_top(scaled(GAP_M, scale))
        .build();
    grid.add_css_class("gl-properties-grid");
    grid
}

/// Show the read-only Properties window for `paths` in `scope`.
pub fn show(ui: &Rc<WindowUi>, paths: &[PathBuf], scope: Scope) {
    if paths.is_empty() {
        return;
    }

    let scale = ui.process_upgrade().map_or(1.0, |process| process.scale());
    let facts: Vec<Facts> = paths.iter().map(|path| Facts::read(path, scope)).collect();
    let live = Rc::new(Cell::new(true));

    let window = new_window(ui.window().upcast_ref(), scale);
    let root = properties_root();

    let header = gtk::Box::new(gtk::Orientation::Horizontal, scaled(GAP_M, scale));
    header.add_css_class("gl-properties-header");
    if let [fact] = facts.as_slice() {
        let icon = if fact.is_dir {
            icons::image(MockupIcon::Folder)
        } else {
            match file_icon::for_content_type(Some(&fact.content_type)) {
                FileIcon::App(icon) => gtk::Image::from_gicon(&icon),
                _ => gtk::Image::from_icon_name("text-x-generic-symbolic"),
            }
        };
        icon.add_css_class("gl-properties-icon");
        header.append(&icon);
        let name = gtk::Label::builder()
            .label(&fact.name)
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .build();
        name.add_css_class("gl-properties-name");
        header.append(&name);
    } else {
        let title = gtk::Label::builder()
            .label(properties::item_count(&summaries(&facts)))
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .wrap(true)
            .build();
        title.add_css_class("gl-properties-title");
        header.append(&title);
    }
    root.append(&header);

    root.append(&rule());

    let grid = properties_grid(scale);
    root.append(&grid);

    let mut row = 0;
    if let [fact] = facts.as_slice() {
        let kind = format!("{} ({})", fact.type_description, fact.content_type);
        add_row(&grid, row, "Type", &kind);
        row += 1;

        // A real archive file gets the same Format and Contents lines as the
        // archive's own summary, but only when a tab has already listed it:
        // Properties never reads an archive just to show itself.
        if !fact.is_dir
            && let Some(index) = cached_archive_index(ui, &fact.path)
        {
            add_row(&grid, row, "Format", index.kind().label());
            row += 1;
            let totals = fm_core::archive::archive_totals(&index);
            add_row(
                &grid,
                row,
                "Contents",
                &properties::folder_size_text(
                    totals.bytes,
                    &properties::contents_text(totals.files, totals.folders),
                    false,
                ),
            );
            row += 1;
        }

        if fact.is_dir {
            let size = add_row(&grid, row, "Size", properties::CALCULATING);
            row += 1;
            let alive = live.clone();
            start_folder_size(
                fact.path.clone(),
                scope,
                alive,
                Rc::new(move |result| {
                    let text = match result {
                        ScanResult::Sized(size) => {
                            let unreadable =
                                properties::has_unreadable_entries(&size.totals.partial);
                            properties::folder_size_text(
                                size.totals.contents_bytes,
                                &size.totals.contains_text(),
                                unreadable,
                            )
                        }
                        ScanResult::Unavailable(RootState::PermissionDenied) => {
                            "Unavailable (permission denied)".to_string()
                        }
                        ScanResult::Unavailable(RootState::Remote) => {
                            "Not calculated for remote folders".to_string()
                        }
                        ScanResult::Unavailable(_) | ScanResult::Cancelled => {
                            "Unavailable".to_string()
                        }
                    };
                    set_value(&size, "Size", &text);
                }),
            );
        } else {
            add_row(&grid, row, "Size", &properties::file_size_text(fact.size));
            row += 1;
        }

        if let Some(parent) = fact.path.parent() {
            add_location(&grid, row, ui, parent);
            row += 1;
        }

        if let Some(target) = &fact.symlink {
            let text = if fact.broken_link {
                format!("{target} (broken link)")
            } else {
                target.clone()
            };
            add_row(&grid, row, "Link target", &text);
            row += 1;
        }

        add_row(&grid, row, "Created", &properties::date_text(fact.created));
        row += 1;
        add_row(
            &grid,
            row,
            "Modified",
            &properties::date_text(fact.modified),
        );
        row += 1;
        add_row(
            &grid,
            row,
            "Accessed",
            &properties::date_text(fact.accessed),
        );
        row += 1;

        add_row(&grid, row, "Owner", &fact.owner);
        row += 1;
        add_row(&grid, row, "Group", &fact.group);
        row += 1;

        if fact.broken_link {
            // A link's own mode is always 0777 on Linux and means nothing; the
            // target that would carry real permissions is missing.
            add_row(
                &grid,
                row,
                "Permissions",
                properties::BROKEN_LINK_PERMISSIONS,
            );
            row += 1;
        } else {
            let permissions = properties::permissions(fact.mode, fact.is_dir);
            add_row(&grid, row, "Owner permissions", permissions.owner);
            row += 1;
            add_row(&grid, row, "Group permissions", permissions.group);
            row += 1;
            add_row(&grid, row, "Others permissions", permissions.others);
            row += 1;
            if permissions.executable {
                add_row(&grid, row, "Executable", "Yes");
                row += 1;
            }
            add_row(&grid, row, "Mode", &permissions.octal);
            row += 1;
        }

        if fact.is_file && !fact.is_dir {
            add_opens_with(&grid, row, ui, fact, scale);
            row += 1;
        }

        add_disk(&grid, row, ui, fact, scope, scale);
    } else {
        add_multi_size(&grid, &mut row, &facts, scope, live.clone());

        if let Some(parent) = properties::common_parent(paths) {
            add_location(&grid, row, ui, &parent);
            row += 1;
        }

        add_row(
            &grid,
            row,
            "Type",
            &properties::type_tally(&summaries(&facts)),
        );
    }

    window.set_child(Some(&root));
    escape_closes(&window);

    let window_live = live.clone();
    window.connect_destroy(move |_| window_live.set(false));

    crate::log!(
        "properties",
        "opened for {} item(s) in the {} scope",
        facts.len(),
        scope.as_str()
    );
    window.present();
}

/// What an archive Properties window describes: rows inside one archive, or
/// the archive as a whole.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ArchiveRequest {
    Entries {
        archive: PathBuf,
        paths: Vec<PathBuf>,
    },
    Summary {
        archive: PathBuf,
    },
}

impl ArchiveRequest {
    fn archive(&self) -> &Path {
        match self {
            Self::Entries { archive, .. } | Self::Summary { archive } => archive,
        }
    }
}

/// Show Properties for rows inside `archive`. The index comes from the same
/// four-entry cache A2 fills; when it has been evicted, `index` is `None` and
/// the window fills itself when the archive has been read off the GTK thread.
pub fn show_archive_entries(
    ui: &Rc<WindowUi>,
    archive: &Path,
    index: Option<Arc<ArchiveIndex>>,
    paths: &[PathBuf],
) {
    show_archive(
        ui,
        ArchiveRequest::Entries {
            archive: archive.to_path_buf(),
            paths: paths.to_vec(),
        },
        index,
    );
}

/// Show Properties of the archive as a whole, from inside it.
pub fn show_archive_summary(ui: &Rc<WindowUi>, archive: &Path, index: Option<Arc<ArchiveIndex>>) {
    show_archive(
        ui,
        ArchiveRequest::Summary {
            archive: archive.to_path_buf(),
        },
        index,
    );
}

fn show_archive(ui: &Rc<WindowUi>, request: ArchiveRequest, index: Option<Arc<ArchiveIndex>>) {
    let scale = ui.process_upgrade().map_or(1.0, |process| process.scale());
    let window = new_window(ui.window().upcast_ref(), scale);
    let root = properties_root();
    window.set_child(Some(&root));
    escape_closes(&window);
    let live = Rc::new(Cell::new(true));
    let window_live = live.clone();
    window.connect_destroy(move |_| window_live.set(false));

    let open = archive_opener(ui);
    match index {
        Some(index) => render_archive(&root, &request, &index, scale, &open),
        None => {
            let loading = gtk::Label::builder()
                .label("Reading the archive…")
                .halign(gtk::Align::Start)
                .xalign(0.0)
                .build();
            loading.add_css_class("gl-properties-value");
            root.append(&loading);
            start_archive_index(ui, request.clone(), root.clone(), scale, open, live);
        }
    }

    crate::log!(
        "properties",
        "opened archive properties for {}",
        request.archive().display()
    );
    window.present();
}

fn archive_opener(ui: &Rc<WindowUi>) -> Rc<dyn Fn(&Path)> {
    let ui = ui.clone();
    Rc::new(move |path: &Path| {
        ui.dispatch(
            fm_core::command::Caller::Ui,
            fm_core::command::Invocation::new(
                "tab.new",
                vec![("path".to_string(), path.to_string_lossy().into_owned())],
            ),
        );
    })
}

/// Read an archive the cache no longer holds, then render it into the window
/// that is already open. The worker is a plain thread polled from the GTK
/// main loop, the same shape A2's listing uses.
fn start_archive_index(
    ui: &Rc<WindowUi>,
    request: ArchiveRequest,
    root: gtk::Box,
    scale: f64,
    open: Rc<dyn Fn(&Path)>,
    live: Rc<Cell<bool>>,
) {
    let archive = request.archive().to_path_buf();
    let cache = ui.process_upgrade().map(|process| process.archive_cache());
    let password = ui
        .process_upgrade()
        .and_then(|process| process.archive_password(&archive));
    let cancel = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = std::sync::mpsc::channel();
    let thread_cancel = cancel.clone();
    let thread_archive = archive.clone();
    let spawned = std::thread::Builder::new()
        .name("properties-archive".to_string())
        .spawn(move || {
            let limits = fm_core::archive::ArchiveLimits::default();
            let options = password.as_ref().map_or_else(
                || ReadOptions::new(limits),
                |password| ReadOptions::with_password(limits, password),
            );
            let result = fm_core::archive::list(&thread_archive, &options, &|| {
                thread_cancel.load(Ordering::Relaxed)
            });
            let _ = sender.send(result);
        });
    if spawned.is_err() {
        clear_properties(&root);
        append_archive_error(&root, "Could not read the archive.");
        return;
    }

    glib::timeout_add_local(Duration::from_millis(30), move || {
        if !live.get() {
            cancel.store(true, Ordering::Relaxed);
            return glib::ControlFlow::Break;
        }
        match receiver.try_recv() {
            Ok(Ok(index)) => {
                let index = Arc::new(index);
                if let Some(cache) = &cache
                    && let Some(key) = CacheKey::for_path(&archive)
                {
                    cache.insert(key, index.clone());
                }
                clear_properties(&root);
                render_archive(&root, &request, &index, scale, &open);
                glib::ControlFlow::Break
            }
            Ok(Err(error)) => {
                clear_properties(&root);
                append_archive_error(&root, &error.to_string());
                glib::ControlFlow::Break
            }
            Err(TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(TryRecvError::Disconnected) => {
                clear_properties(&root);
                append_archive_error(&root, "Could not read the archive.");
                glib::ControlFlow::Break
            }
        }
    });
}

fn clear_properties(root: &gtk::Box) {
    while let Some(child) = root.first_child() {
        root.remove(&child);
    }
}

fn append_archive_error(root: &gtk::Box, message: &str) {
    let label = gtk::Label::builder()
        .label(message)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .wrap(true)
        .build();
    label.add_css_class("gl-properties-value");
    root.append(&label);
}

fn render_archive(
    root: &gtk::Box,
    request: &ArchiveRequest,
    index: &ArchiveIndex,
    scale: f64,
    open: &Rc<dyn Fn(&Path)>,
) {
    clear_properties(root);
    match request {
        ArchiveRequest::Summary { archive } => {
            let metadata = std::fs::metadata(archive).ok();
            let size_on_disk = metadata.as_ref().map_or(0, std::fs::Metadata::len);
            let modified = metadata.and_then(|metadata| metadata.modified().ok());
            let facts = summary_facts(index, archive, size_on_disk, modified);
            render_archive_summary(root, &facts, scale, open);
        }
        ArchiveRequest::Entries { archive, paths } => {
            let entries: Vec<_> = paths
                .iter()
                .filter_map(|path| {
                    let (_, inner) = fm_core::archive::split_path(path)?;
                    if inner.as_os_str().is_empty() {
                        return None;
                    }
                    entry_at(index, &inner).cloned()
                })
                .collect();
            match entries.as_slice() {
                [] => append_archive_error(root, "This archive has no entry for the selection."),
                [entry] => {
                    let facts = entry_facts(index, archive, entry);
                    render_archive_entry(root, &facts, scale, open);
                }
                entries => {
                    let facts = multi_facts(index, archive, entries);
                    render_archive_multi(root, &facts, scale, open);
                }
            }
        }
    }
}

fn render_archive_entry(
    root: &gtk::Box,
    facts: &ArchiveEntryFacts,
    scale: f64,
    open: &Rc<dyn Fn(&Path)>,
) {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, scaled(GAP_M, scale));
    header.add_css_class("gl-properties-header");
    let icon = if facts.is_dir {
        icons::image(MockupIcon::Folder)
    } else {
        match file_icon::for_content_type(Some(&facts.content_type)) {
            FileIcon::App(icon) => gtk::Image::from_gicon(&icon),
            _ => gtk::Image::from_icon_name("text-x-generic-symbolic"),
        }
    };
    icon.add_css_class("gl-properties-icon");
    header.append(&icon);
    let name = gtk::Label::builder()
        .label(&facts.name)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    name.add_css_class("gl-properties-name");
    header.append(&name);
    root.append(&header);
    root.append(&rule());

    let grid = properties_grid(scale);
    root.append(&grid);
    let mut row = 0;
    add_row(&grid, row, "Type", &facts.type_text);
    row += 1;
    if let Some(target) = &facts.link_target {
        add_row(&grid, row, "Link target", target);
        row += 1;
    }
    add_row(&grid, row, "Size", &facts.size_text);
    row += 1;
    if let Some(packed) = &facts.packed_text {
        add_row(&grid, row, "Packed", packed);
        row += 1;
    }
    add_row(&grid, row, "Modified", &facts.modified_text);
    row += 1;

    if let Some(permissions) = &facts.permissions {
        add_row(&grid, row, "Owner permissions", permissions.owner);
        row += 1;
        add_row(&grid, row, "Group permissions", permissions.group);
        row += 1;
        add_row(&grid, row, "Others permissions", permissions.others);
        row += 1;
        if permissions.executable {
            add_row(&grid, row, "Executable", "Yes");
            row += 1;
        }
        add_row(&grid, row, "Mode", &permissions.octal);
        row += 1;
    } else {
        add_row(&grid, row, "Permissions", properties::NOT_STORED);
        row += 1;
    }

    add_inside(
        &grid,
        row,
        &facts.inside_text,
        &facts.inside_path,
        scale,
        open,
    );
    row += 1;

    if !facts.notes.is_empty() {
        add_row(&grid, row, "Notes", &facts.notes.join("\n"));
    }
}

fn render_archive_multi(
    root: &gtk::Box,
    facts: &ArchiveMultiFacts,
    scale: f64,
    open: &Rc<dyn Fn(&Path)>,
) {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header.add_css_class("gl-properties-header");
    let title = gtk::Label::builder()
        .label(&facts.item_count)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .wrap(true)
        .build();
    title.add_css_class("gl-properties-title");
    header.append(&title);
    root.append(&header);
    root.append(&rule());

    let grid = properties_grid(scale);
    root.append(&grid);
    let mut row = 0;
    add_row(&grid, row, "Size", &facts.size_text);
    row += 1;
    if let Some(packed) = &facts.packed_text {
        add_row(&grid, row, "Packed", packed);
        row += 1;
    }
    add_row(&grid, row, "Type", &facts.type_tally);
    row += 1;
    add_inside(
        &grid,
        row,
        &facts.inside_text,
        &facts.inside_path,
        scale,
        open,
    );
}

fn render_archive_summary(
    root: &gtk::Box,
    facts: &ArchiveSummaryFacts,
    scale: f64,
    open: &Rc<dyn Fn(&Path)>,
) {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, scaled(GAP_M, scale));
    header.add_css_class("gl-properties-header");
    let (content_type, _) = gio::content_type_guess(Some(&facts.name), None);
    let icon = match file_icon::for_content_type(Some(content_type.as_str())) {
        FileIcon::App(icon) => gtk::Image::from_gicon(&icon),
        _ => gtk::Image::from_icon_name("package-x-generic-symbolic"),
    };
    icon.add_css_class("gl-properties-icon");
    header.append(&icon);
    let name = gtk::Label::builder()
        .label(&facts.name)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    name.add_css_class("gl-properties-name");
    header.append(&name);
    root.append(&header);
    root.append(&rule());

    let grid = properties_grid(scale);
    root.append(&grid);
    let mut row = 0;
    add_row(&grid, row, "Format", facts.format);
    row += 1;
    add_archive_file(&grid, row, &facts.path, facts.size_on_disk, scale, open);
    row += 1;
    add_row(&grid, row, "Contents", &facts.contents_text);
    row += 1;
    add_row(&grid, row, "Compression", &facts.compression_text);
    row += 1;
    if facts.encrypted_entries > 0 {
        add_row(
            &grid,
            row,
            "Encrypted entries",
            &facts.encrypted_entries.to_string(),
        );
        row += 1;
    }
    add_row(&grid, row, "Modified", &facts.modified_text);
}

fn add_inside(
    grid: &gtk::Grid,
    row: i32,
    text: &str,
    path: &Path,
    scale: f64,
    open: &Rc<dyn Fn(&Path)>,
) {
    let row_box = value_box(scale);
    row_box.set_hexpand(true);
    let link = gtk::LinkButton::with_label(&folder_uri(path), text);
    link.add_css_class("gl-properties-link");
    link.set_halign(gtk::Align::Start);
    link.set_tooltip_text(Some("Open this folder in a new tab"));
    let path = path.to_path_buf();
    let open = open.clone();
    link.connect_activate_link(move |_| {
        open(&path);
        glib::Propagation::Stop
    });
    row_box.append(&link);
    add_clickable_row(grid, row, "Inside", &row_box, &format!("Inside: {text}"));
}

fn add_archive_file(
    grid: &gtk::Grid,
    row: i32,
    path: &Path,
    size_on_disk: u64,
    scale: f64,
    open: &Rc<dyn Fn(&Path)>,
) {
    let row_box = value_box(scale);
    row_box.set_hexpand(true);
    let text = path.to_string_lossy().into_owned();
    let link = gtk::LinkButton::with_label(&folder_uri(path), &text);
    link.add_css_class("gl-properties-link");
    link.set_halign(gtk::Align::Start);
    link.set_tooltip_text(Some("Open the folder that holds this archive in a new tab"));
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let open = open.clone();
    link.connect_activate_link(move |_| {
        open(&parent);
        glib::Propagation::Stop
    });
    row_box.append(&link);
    let size = gtk::Label::builder()
        .label(format!("— {}", fm_core::preview::format_size(size_on_disk)))
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .build();
    size.add_css_class("gl-properties-value");
    row_box.append(&size);
    add_clickable_row(
        grid,
        row,
        "Archive file",
        &row_box,
        &format!("Archive file: {text}"),
    );
}

fn folder_uri(path: &Path) -> String {
    glib::filename_to_uri(path, None)
        .map(|uri| uri.to_string())
        .unwrap_or_else(|_| "file:///".to_string())
}

/// The index a tab has already listed, if the four-entry cache still holds
/// it. Properties never reads an uncached archive for this.
fn cached_archive_index(ui: &Rc<WindowUi>, path: &Path) -> Option<Arc<ArchiveIndex>> {
    ui.process_upgrade()
        .and_then(|process| process.archive_cache().latest(path))
}

fn summaries(facts: &[Facts]) -> Vec<SummaryItem> {
    facts
        .iter()
        .map(|fact| SummaryItem {
            is_dir: fact.is_dir,
            type_description: fact.type_description.clone(),
        })
        .collect()
}

fn add_row(grid: &gtk::Grid, row: i32, name: &str, value: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(name)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .build();
    label.add_css_class("gl-properties-label");
    grid.attach(&label, 0, row, 1, 1);

    let value_label = gtk::Label::builder()
        .label(value)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .hexpand(true)
        .build();
    value_label.add_css_class("gl-properties-value");
    set_value(&value_label, name, value);
    grid.attach(&value_label, 1, row, 1, 1);
    value_label
}

fn set_value(label: &gtk::Label, name: &str, value: &str) {
    label.set_label(value);
    let accessible = format!("{name}: {value}");
    label.update_property(&[gtk::accessible::Property::Label(&accessible)]);
}

fn value_box(scale: f64) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, scaled(GAP_S, scale))
}

fn add_clickable_row(
    grid: &gtk::Grid,
    row: i32,
    name: &str,
    widget: &impl IsA<gtk::Widget>,
    accessible: &str,
) {
    let label = gtk::Label::builder()
        .label(name)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .build();
    label.add_css_class("gl-properties-label");
    grid.attach(&label, 0, row, 1, 1);
    let value = widget.upcast_ref::<gtk::Widget>();
    value.update_property(&[gtk::accessible::Property::Label(accessible)]);
    grid.attach(value, 1, row, 1, 1);
}

fn add_location(grid: &gtk::Grid, row: i32, ui: &Rc<WindowUi>, folder: &Path) {
    let text = folder.to_string_lossy().into_owned();
    let uri = glib::filename_to_uri(folder, None)
        .map(|uri| uri.to_string())
        .unwrap_or_else(|_| "file:///".to_string());
    let link = gtk::LinkButton::with_label(&uri, &text);
    link.add_css_class("gl-properties-link");
    link.set_halign(gtk::Align::Start);
    link.set_tooltip_text(Some("Open this folder in a new tab"));
    let ui = ui.clone();
    let path = text.clone();
    link.connect_activate_link(move |_| {
        ui.dispatch(
            fm_core::command::Caller::Ui,
            fm_core::command::Invocation::new("tab.new", vec![("path".to_string(), path.clone())]),
        );
        glib::Propagation::Stop
    });
    add_clickable_row(grid, row, "Location", &link, &format!("Location: {text}"));
}

fn add_opens_with(grid: &gtk::Grid, row: i32, ui: &Rc<WindowUi>, fact: &Facts, scale: f64) {
    let default = gio::AppInfo::default_for_type(&fact.content_type, false);
    let row_box = value_box(scale);
    row_box.set_hexpand(true);
    if let Some(app) = &default {
        if let Some(icon) = app.icon() {
            let image = gtk::Image::from_gicon(&icon);
            image.add_css_class("gl-properties-icon");
            row_box.append(&image);
        }
        let name = gtk::Label::builder()
            .label(app.name().to_string())
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .hexpand(true)
            .build();
        name.add_css_class("gl-properties-value");
        row_box.append(&name);
    } else {
        let name = gtk::Label::builder()
            .label("No application")
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .hexpand(true)
            .build();
        name.add_css_class("gl-properties-value");
        row_box.append(&name);
    }

    let change = gtk::Button::with_label("Change…");
    change.add_css_class("gl-properties-button");
    change.set_valign(gtk::Align::Center);
    change.set_tooltip_text(Some("Choose the application that opens this file"));
    change.update_property(&[gtk::accessible::Property::Label(
        "Change the application that opens this file",
    )]);
    let ui_change = ui.clone();
    let path = fact.path.clone();
    change.connect_clicked(move |_| {
        crate::app::openwith::show_chooser(&ui_change, vec![path.clone()]);
    });
    row_box.append(&change);

    let accessible = default
        .map(|app| format!("Opens with: {}", app.name()))
        .unwrap_or_else(|| "Opens with: no application".to_string());
    add_clickable_row(grid, row, "Opens with", &row_box, &accessible);
}

fn add_disk(grid: &gtk::Grid, row: i32, ui: &Rc<WindowUi>, fact: &Facts, scope: Scope, scale: f64) {
    let row_box = value_box(scale);
    row_box.set_hexpand(true);
    let info = gfile(&fact.path, scope)
        .query_filesystem_info(SIZE_ATTRIBUTES, None::<&gio::Cancellable>)
        .ok();
    let text = match info {
        Some(info) => {
            let free = info.attribute_uint64("filesystem::free");
            let total = info.attribute_uint64("filesystem::size");
            format!(
                "{} free of {}",
                fm_core::preview::format_size(free),
                fm_core::preview::format_size(total)
            )
        }
        None => properties::UNKNOWN.to_string(),
    };
    let value = gtk::Label::builder()
        .label(&text)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .hexpand(true)
        .build();
    value.add_css_class("gl-properties-value");
    row_box.append(&value);

    if fact.is_dir {
        let baobab =
            crate::fileops::menu::find_on_path("baobab", std::env::var_os("PATH").as_deref())
                .is_some();
        let usage = gtk::Button::from_icon_name("drive-harddisk-symbolic");
        usage.add_css_class("gl-icon-button");
        usage.set_valign(gtk::Align::Center);
        usage.set_sensitive(baobab);
        usage.set_tooltip_text(Some(if baobab {
            "Disk Usage"
        } else {
            crate::fileops::menu::BAOBAB_MISSING
        }));
        usage.update_property(&[gtk::accessible::Property::Label("Disk Usage")]);
        let ui_usage = ui.clone();
        let folder = fact.path.to_string_lossy().into_owned();
        usage.connect_clicked(move |_| {
            ui_usage.dispatch(
                fm_core::command::Caller::Ui,
                fm_core::command::Invocation::new(
                    "app.disk-usage",
                    vec![("path".to_string(), folder.clone())],
                ),
            );
        });
        row_box.append(&usage);
    }

    add_clickable_row(grid, row, "Disk", &row_box, &format!("Disk: {text}"));
}

fn add_multi_size(
    grid: &gtk::Grid,
    row: &mut i32,
    facts: &[Facts],
    scope: Scope,
    live: Rc<Cell<bool>>,
) {
    let file_bytes: u64 = facts
        .iter()
        .filter(|fact| !fact.is_dir)
        .map(|fact| fact.size)
        .sum();
    let folder_count = facts.iter().filter(|fact| fact.is_dir).count();
    let initial = if folder_count > 0 {
        properties::CALCULATING.to_string()
    } else {
        fm_core::preview::format_size(file_bytes)
    };
    let label = add_row(grid, *row, "Size", &initial);
    *row += 1;
    if folder_count == 0 {
        return;
    }

    let state = Rc::new(RefCell::new(MultiSizeState {
        total: file_bytes,
        pending: folder_count,
        unreadable: false,
    }));
    for fact in facts.iter().filter(|fact| fact.is_dir) {
        let state = state.clone();
        let label = label.clone();
        let live = live.clone();
        start_folder_size(
            fact.path.clone(),
            scope,
            live,
            Rc::new(move |result| {
                let mut state = state.borrow_mut();
                match result {
                    ScanResult::Sized(size) => {
                        state.total = state.total.saturating_add(size.totals.contents_bytes);
                        state.unreadable |=
                            properties::has_unreadable_entries(&size.totals.partial);
                    }
                    ScanResult::Unavailable(RootState::PermissionDenied)
                    | ScanResult::Unavailable(RootState::Unavailable) => {
                        state.unreadable = true;
                    }
                    ScanResult::Unavailable(_) | ScanResult::Cancelled => {}
                }
                state.pending = state.pending.saturating_sub(1);
                if state.pending == 0 {
                    let mut text = fm_core::preview::format_size(state.total);
                    if state.unreadable {
                        text.push('\n');
                        text.push_str(properties::UNREADABLE_NOTE);
                    }
                    set_value(&label, "Size", &text);
                }
            }),
        );
    }
}

struct MultiSizeState {
    total: u64,
    pending: usize,
    unreadable: bool,
}

/// Run the existing folder-size walk for one Properties window. The walker is
/// the same `scan_with_root`; the administrator scope only swaps the GIO
/// source so a root-only tree is read through GVfs.
fn start_folder_size(
    path: PathBuf,
    scope: Scope,
    live: Rc<Cell<bool>>,
    apply: Rc<dyn Fn(ScanResult)>,
) {
    let (sender, receiver) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("properties-size".to_string())
        .spawn(move || {
            let result = size_folder(&path, scope);
            let _ = sender.send(result);
        });

    glib::timeout_add_local(Duration::from_millis(100), move || {
        if !live.get() {
            return glib::ControlFlow::Break;
        }
        match receiver.try_recv() {
            Ok(result) => {
                apply(result);
                glib::ControlFlow::Break
            }
            Err(TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(TryRecvError::Disconnected) => glib::ControlFlow::Break,
        }
    });
}

fn size_folder(path: &Path, scope: Scope) -> ScanResult {
    let (probe, source): (RootProbe, Box<dyn ScanSource>) = match scope {
        Scope::User => (probe_native(path), Box::new(NativeSource)),
        Scope::Admin => (admin_probe(path), Box::new(AdminSource)),
    };
    let Some(identity) = probe.identity.clone() else {
        return ScanResult::Unavailable(probe.state);
    };
    scan_with_root(
        &identity,
        &probe,
        ScanPolicy::default(),
        source.as_ref(),
        &SystemClock,
        &|| false,
        &mut |_| {},
    )
}

/// The GIO source for a folder in an administrator tab. The walk itself is
/// still `fm_core::folder_size::scan_with_root`; only the filesystem boundary is
/// different.
struct AdminSource;

impl ScanSource for AdminSource {
    fn probe(&self, path: &Path) -> RootProbe {
        admin_probe(path)
    }

    fn lstat(&self, path: &Path) -> io::Result<EntryMeta> {
        admin_info(path).map(|info| entry_meta(&info))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Box<dyn DirReader + '_>> {
        let file = gfile(path, Scope::Admin);
        let enumerator = file
            .enumerate_children(
                LIST_ATTRIBUTES,
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                None::<&gio::Cancellable>,
            )
            .map_err(io_error)?;
        Ok(Box::new(AdminDir {
            parent: path.to_path_buf(),
            enumerator,
        }))
    }
}

struct AdminDir {
    parent: PathBuf,
    enumerator: gio::FileEnumerator,
}

impl DirReader for AdminDir {
    fn next_entry(&mut self) -> Option<io::Result<PathBuf>> {
        match self.enumerator.next() {
            Some(Ok(info)) => Some(Ok(self.parent.join(info.name()))),
            Some(Err(error)) => Some(Err(io_error(error))),
            None => None,
        }
    }
}

fn admin_probe(path: &Path) -> RootProbe {
    let info = match admin_info(path) {
        Ok(info) => info,
        Err(error) => {
            let state = match error.kind() {
                io::ErrorKind::NotFound => RootState::Missing,
                io::ErrorKind::PermissionDenied => RootState::PermissionDenied,
                _ => RootState::Unavailable,
            };
            return RootProbe::unavailable(state);
        }
    };
    let meta = entry_meta(&info);
    let identity = RootIdentity {
        path: path.to_path_buf(),
        device: meta.device,
        inode: meta.inode,
        modified_sec: meta.modified_sec,
        modified_nsec: meta.modified_nsec,
    };
    let state = match meta.kind {
        EntryKind::Directory => RootState::Ready,
        EntryKind::Symlink => RootState::Symlink,
        EntryKind::File | EntryKind::Other => RootState::Unavailable,
    };
    RootProbe {
        state,
        identity: Some(identity),
        meta: Some(meta),
    }
}

fn admin_info(path: &Path) -> Result<gio::FileInfo, io::Error> {
    gfile(path, Scope::Admin)
        .query_info(
            LIST_ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            None::<&gio::Cancellable>,
        )
        .map_err(io_error)
}

fn entry_meta(info: &gio::FileInfo) -> EntryMeta {
    let kind = match info.file_type() {
        gio::FileType::Regular => EntryKind::File,
        gio::FileType::Directory => EntryKind::Directory,
        gio::FileType::SymbolicLink => EntryKind::Symlink,
        _ => EntryKind::Other,
    };
    let usec = i64::from(info.attribute_uint32("time::modified-usec"));
    EntryMeta {
        device: u64::from(info.attribute_uint32("unix::device")),
        inode: info.attribute_uint64("unix::inode"),
        size: u64::try_from(info.size()).unwrap_or(0),
        blocks: info.attribute_uint64("unix::blocks"),
        nlink: u64::from(info.attribute_uint32("unix::nlink")),
        kind,
        modified_sec: i64::try_from(info.attribute_uint64("time::modified")).unwrap_or(0),
        modified_nsec: usec.saturating_mul(1_000),
    }
}

fn io_error(error: glib::Error) -> io::Error {
    let message = error.message().to_string();
    let kind = if message.contains("No such file") || message.contains("not found") {
        io::ErrorKind::NotFound
    } else if message.contains("Permission denied") || message.contains("permission") {
        io::ErrorKind::PermissionDenied
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::archive::{ArchiveKind, CreateOptions, ReadOptions, create, list};

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gimbal-p2bg-properties-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch");
        path
    }

    fn pump(millis: u64) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_millis(millis);
        while std::time::Instant::now() < deadline {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn widget_text(widget: &gtk::Widget) -> Option<String> {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            return Some(label.text().to_string());
        }
        if let Some(button) = widget.downcast_ref::<gtk::Button>()
            && let Some(label) = button.label()
        {
            return Some(label.to_string());
        }
        let mut text = String::new();
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(part) = widget_text(&widget) {
                text.push_str(&part);
            }
            child = widget.next_sibling();
        }
        (!text.is_empty()).then_some(text)
    }

    fn archive_rows(window: &gtk::Window) -> Vec<(String, String)> {
        let root = window
            .child()
            .and_then(|child| child.downcast::<gtk::Box>().ok())
            .expect("the properties root");
        let grid = root
            .last_child()
            .and_then(|child| child.downcast::<gtk::Grid>().ok())
            .expect("the properties grid");
        let mut rows = Vec::new();
        let mut row = 0;
        while let (Some(name), Some(value)) = (grid.child_at(0, row), grid.child_at(1, row)) {
            rows.push((
                widget_text(&name).unwrap_or_default(),
                widget_text(&value).unwrap_or_default(),
            ));
            row += 1;
        }
        rows
    }

    /// P2at/P2ba's shape: a real GTK process with its own scratch XDG dirs.
    /// It builds a zip with A1's own create, then shows Properties for a row
    /// inside it.
    #[test]
    fn real_properties_on_an_archive_row_finds_size_packed_and_inside() {
        let scratch = scratch("outer");
        let config = scratch.join("config");
        let state = scratch.join("state");
        let data = scratch.join("data");
        std::fs::create_dir_all(&config).expect("scratch config");
        std::fs::create_dir_all(&state).expect("scratch state");
        std::fs::create_dir_all(&data).expect("scratch data");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "app::properties::tests::real_properties_on_an_archive_row_finds_size_packed_and_inside_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .output()
            .expect("the real Properties regression");
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            output.status.success(),
            "the real Properties regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the inner Properties regression did not run"
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess Properties regression"]
    fn real_properties_on_an_archive_row_finds_size_packed_and_inside_inner() {
        gtk::init().expect("the Properties regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let scratch = scratch("inner");
        let source = scratch.join("source");
        std::fs::create_dir_all(source.join("pics")).expect("source folder");
        std::fs::write(source.join("pics/large.txt"), vec![b'a'; 3000]).expect("large.txt");
        let zip = scratch.join("sample.zip");
        create(
            ArchiveKind::Zip,
            &[source.join("pics")],
            &source,
            &zip,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .expect("scratch zip");
        let index = list(&zip, &ReadOptions::default(), &|| false).expect("index");

        let parent = gtk::Window::new();
        parent.set_default_size(800, 600);
        let window = new_window(&parent, 1.0);
        let root = properties_root();
        window.set_child(Some(&root));
        let open: Rc<dyn Fn(&Path)> = Rc::new(|_| {});
        let request = ArchiveRequest::Entries {
            archive: zip.clone(),
            paths: vec![zip.join("pics/large.txt")],
        };
        render_archive(&root, &request, &index, 1.0, &open);
        window.present();
        pump(150);

        let rows = archive_rows(&window);
        let value = |name: &str| {
            rows.iter()
                .find(|(label, _)| label == name)
                .map(|(_, value)| value.clone())
        };
        let size = value("Size").expect("the Size row");
        assert!(size.contains("3000 bytes"), "{size}");
        let packed = value("Packed").expect("the Packed row");
        assert!(packed.contains("packed ("), "{packed}");
        let inside = value("Inside").expect("the Inside row");
        assert!(inside.contains("sample.zip › pics"), "{inside}");

        window.destroy();
        parent.destroy();
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
