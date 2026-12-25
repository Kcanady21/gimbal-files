// SPDX-License-Identifier: GPL-3.0-or-later
//! The conflict menu, the item and background menus, the rename and
//! new-folder popovers, and the folder chooser.
//!
//! Every action is a named command. The dialogs only collect an answer or a
//! name; the window's command path does the work.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use fm_core::archive::{ArchiveKind, free_archive_name};
use fm_core::command::{Caller, Invocation};
use fm_core::fileops::{Decision, compress_file_name, default_compress_stem, is_valid_name};
use gtk::{gdk, gio, glib};

use crate::fileops::conflict::ConflictFlow;
use crate::fileops::menu::{MenuAction, MenuItem};
use crate::frame::WindowUi;
use crate::look::tokens::{DEFAULT_H, scaled};

pub type ConflictDone = Rc<dyn Fn(fm_core::fileops::Decisions)>;

/// Show a popover built from the pure menu.
/// Show a command menu on `anchor`, named `name` in the popup log. `at` is a
/// point in the anchor's coordinates to aim at; without it the popover points
/// at the whole anchor, which suits a small widget like a grid cell.
pub fn show_menu(
    ui: &Rc<WindowUi>,
    name: &str,
    anchor: &gtk::Widget,
    items: &[MenuItem],
    at: Option<(f64, f64)>,
) {
    let popover = popover_at(anchor, at);
    let menu = vbox(&["gl-menu"]);

    if items.is_empty() {
        menu.append(
            &gtk::Label::builder()
                .label("No actions")
                .css_classes(["gl-menu-item"])
                .build(),
        );
    }

    for item in items {
        if item.separator {
            let rule = gtk::Box::new(gtk::Orientation::Vertical, 0);
            rule.add_css_class("gl-rule");
            rule.add_css_class("inset");
            rule.set_hexpand(true);
            menu.append(&rule);
            continue;
        }
        let button = gtk::Button::new();
        button.add_css_class("gl-menu-item");
        button.set_sensitive(item.enabled);
        if let Some(tooltip) = item.tooltip {
            button.set_tooltip_text(Some(tooltip));
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        if let Some(icon) = item.icon {
            row.append(&gtk::Image::from_icon_name(icon));
        }
        row.append(
            &gtk::Label::builder()
                .label(&item.label)
                .halign(gtk::Align::Start)
                .hexpand(true)
                .build(),
        );
        button.set_child(Some(&row));
        let popover_click = popover.downgrade();
        let ui_click = ui.clone();
        let anchor_click = anchor.downgrade();
        let item = item.clone();
        button.connect_clicked(move |_| {
            let Some(popover_click) = popover_click.upgrade() else {
                return;
            };
            let Some(anchor) = anchor_click.upgrade() else {
                return;
            };
            take_down(&popover_click);
            if matches!(item.action, MenuAction::Command(_)) {
                run_action(&ui_click, &anchor, &item, at);
            } else {
                // Finish the menu button's event before opening another popup
                // or a chooser that can take input focus.
                let ui = ui_click.clone();
                let item = item.clone();
                glib::idle_add_local_once(move || {
                    if anchor.is_mapped() {
                        run_action(&ui, &anchor, &item, at);
                    }
                });
            }
        });
        menu.append(&button);
    }

    // A dozen or more rows can outgrow a short window, and the menu may flip
    // above its anchor, so the cap is the whole window minus one margin
    // (P2aw). Built fresh with the popover, so a resized window is honoured
    // on the next open.
    let scale = ui
        .process_upgrade()
        .map(|process| process.scale())
        .unwrap_or(1.0);
    let window = ui.window();
    let window_height = if window.height() > 0 {
        window.height()
    } else {
        scaled(f64::from(DEFAULT_H), scale)
    };
    let cap = crate::popup::menu_height_cap(scale, window_height, 0);
    let scroller = crate::popup::capped_scroller(&menu, cap, window.width());
    popover.set_child(Some(&scroller));
    close_on_closed(&popover);
    crate::popup::show_named(name, &popover);
}

fn run_action(ui: &Rc<WindowUi>, anchor: &gtk::Widget, item: &MenuItem, at: Option<(f64, f64)>) {
    match &item.action {
        MenuAction::Command(arguments) => {
            ui.dispatch(Caller::Ui, Invocation::new(item.command, arguments.clone()));
        }
        MenuAction::Rename { path } => open_rename(ui, anchor, path),
        MenuAction::NewFolder { folder } => open_new_folder(ui, anchor, folder, at),
        MenuAction::NewFile { folder } => open_new_file(ui, anchor, folder, at),
        MenuAction::Compress { paths } => open_compress(ui, anchor, paths, at),
        MenuAction::ChooseFolder { command, paths } => {
            choose_folder(ui, command, paths);
        }
    }
}

/// Rename through a small entry popover that pre-selects the name without its
/// extension.
pub fn open_rename(ui: &Rc<WindowUi>, anchor: &gtk::Widget, path: &Path) {
    let Some(path_text) = path.to_str() else {
        crate::log!(
            "fileops",
            "cannot rename a non-UTF-8 name: {}",
            path.display()
        );
        return;
    };
    let popover = gtk::Popover::new();
    popover.set_parent(anchor);
    let box_ = vbox(&["gl-menu"]);
    let entry = gtk::Entry::new();
    let (name, selection) = rename_prefill(path);
    entry.set_text(&name);
    entry.set_placeholder_text(Some("Name"));
    box_.append(&entry);

    let row = hbox(&[]);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("gl-menu-item");
    let popover_cancel = popover.clone();
    cancel.connect_clicked(move |_| take_down(&popover_cancel));

    let rename = gtk::Button::with_label("Rename");
    rename.add_css_class("gl-menu-item");
    let ui_rename = ui.clone();
    let popover_rename = popover.clone();
    let entry_rename = entry.clone();
    let path_rename = path_text.to_string();
    rename.connect_clicked(move |_| {
        let name = entry_rename.text().to_string();
        take_down(&popover_rename);
        dispatch_rename(&ui_rename, &path_rename, name);
    });
    row.append(&cancel);
    row.append(&rename);
    box_.append(&row);
    popover.set_child(Some(&box_));

    let ui_enter = ui.clone();
    let popover_enter = popover.clone();
    let path_enter = path_text.to_string();
    let entry_enter = entry.clone();
    entry.connect_activate(move |_| {
        let name = entry_enter.text().to_string();
        take_down(&popover_enter);
        dispatch_rename(&ui_enter, &path_enter, name);
    });

    ui.set_editing(true);
    let ui_closed = ui.clone();
    popover.connect_closed(move |popover| {
        ui_closed.set_editing(false);
        if popover.parent().is_some() {
            popover.unparent();
        }
    });
    crate::popup::show_named("rename item", &popover);
    entry.grab_focus();
    entry.select_region(0, selection);
}

/// The rename entry's text and how many characters to pre-select. The entry
/// holds the whole name and selects the part before the extension, so typing
/// replaces only that. It once held just the stem, and the rename then dropped
/// the extension.
fn rename_prefill(path: &Path) -> (String, i32) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.clone());
    let selection = i32::try_from(stem.chars().count()).unwrap_or(i32::MAX);
    (name, selection)
}

fn dispatch_rename(ui: &Rc<WindowUi>, path: &str, name: String) {
    if name.is_empty() {
        crate::log!("fileops", "an empty rename was ignored");
        return;
    }
    ui.dispatch(
        Caller::Ui,
        Invocation::new(
            "file.rename",
            vec![
                ("path".to_string(), path.to_string()),
                ("name".to_string(), name),
            ],
        ),
    );
}

/// New Folder through an entry popover.
fn open_new_folder(ui: &Rc<WindowUi>, anchor: &gtk::Widget, folder: &Path, at: Option<(f64, f64)>) {
    open_name_form(ui, anchor, folder, at, NameKind::Folder);
}

/// New File through the same entry popover. The destination is bound to the
/// folder whose background menu was opened.
fn open_new_file(ui: &Rc<WindowUi>, anchor: &gtk::Widget, folder: &Path, at: Option<(f64, f64)>) {
    open_name_form(ui, anchor, folder, at, NameKind::File);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameKind {
    Folder,
    File,
}

impl NameKind {
    fn command(self) -> &'static str {
        match self {
            NameKind::Folder => "file.new-folder",
            NameKind::File => "file.new-file",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            NameKind::Folder => "Folder name",
            NameKind::File => "File name",
        }
    }

    fn empty_log(self) -> &'static str {
        match self {
            NameKind::Folder => "an empty folder name was ignored",
            NameKind::File => "an empty file name was ignored",
        }
    }
}

/// The shared New Folder / New File name form: the original click rectangle,
/// an idle after the menu closes (P2af), Enter / Create / Cancel, and a
/// destination captured from the menu that opened it.
fn open_name_form(
    ui: &Rc<WindowUi>,
    anchor: &gtk::Widget,
    folder: &Path,
    at: Option<(f64, f64)>,
    kind: NameKind,
) {
    let Some(folder_text) = folder.to_str() else {
        crate::log!("fileops", "cannot create an item in a non-UTF-8 path");
        ui.show_summary("This folder's path cannot be used to create an item.", None);
        return;
    };
    // Keep the menu's click position. Anchoring to the whole scroller can
    // put the entry popover against the edge of the window.
    let popover = popover_at(anchor, at);
    let box_ = vbox(&["gl-menu"]);
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some(kind.placeholder()));
    box_.append(&entry);

    let row = hbox(&[]);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("gl-menu-item");
    let popover_cancel = popover.clone();
    cancel.connect_clicked(move |_| take_down(&popover_cancel));

    let create = gtk::Button::with_label("Create");
    create.add_css_class("gl-menu-item");
    let ui_create = ui.clone();
    let popover_create = popover.clone();
    let entry_create = entry.clone();
    let folder_create = folder_text.to_owned();
    create.connect_clicked(move |_| {
        let name = entry_create.text().trim().to_string();
        take_down(&popover_create);
        dispatch_new_name(&ui_create, &folder_create, name, kind);
    });
    row.append(&cancel);
    row.append(&create);
    box_.append(&row);
    popover.set_child(Some(&box_));

    let ui_enter = ui.clone();
    let popover_enter = popover.clone();
    let entry_enter = entry.clone();
    let folder_enter = folder_text.to_owned();
    entry.connect_activate(move |_| {
        let name = entry_enter.text().trim().to_string();
        take_down(&popover_enter);
        dispatch_new_name(&ui_enter, &folder_enter, name, kind);
    });

    ui.set_editing(true);
    let ui_closed = ui.clone();
    popover.connect_closed(move |popover| {
        ui_closed.set_editing(false);
        if popover.parent().is_some() {
            popover.unparent();
        }
    });
    crate::popup::show_named("new-name form", &popover);
    entry.grab_focus();
}

fn dispatch_new_name(ui: &Rc<WindowUi>, folder: &str, name: String, kind: NameKind) {
    if name.is_empty() {
        crate::log!("fileops", "{}", kind.empty_log());
        return;
    }
    ui.dispatch(
        Caller::Ui,
        Invocation::new(
            kind.command(),
            vec![
                ("name".to_string(), name),
                ("in".to_string(), folder.to_string()),
            ],
        ),
    );
}

/// "Compress…": a name, a format, and a collision note. ZIP is always the
/// initial format; the choice is deliberately not remembered between uses.
fn open_compress(
    ui: &Rc<WindowUi>,
    anchor: &gtk::Widget,
    paths: &[PathBuf],
    at: Option<(f64, f64)>,
) {
    let Some(parent) = paths.first().and_then(|path| path.parent()) else {
        ui.show_summary("These items have no folder to compress into.", None);
        return;
    };
    let parent = parent.to_path_buf();
    let stem = default_compress_stem(paths);
    let suggested = free_archive_name(&parent, &stem, ArchiveKind::Zip);
    let suggested_name = suggested
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{stem}.zip"));
    let suggested_stem = suggested_name
        .chars()
        .count()
        .saturating_sub(ArchiveKind::Zip.extension().chars().count() + 1);

    let popover = popover_at(anchor, at);
    let box_ = vbox(&["gl-menu"]);
    let entry = gtk::Entry::new();
    entry.set_text(&suggested_name);
    entry.set_placeholder_text(Some("Archive name"));
    box_.append(&entry);

    let format_row = hbox(&["gl-menu-item"]);
    let format_label = gtk::Label::builder()
        .label("Format")
        .halign(gtk::Align::Start)
        .hexpand(true)
        .build();
    let format_button = gtk::MenuButton::new();
    format_button.add_css_class("gl-menu-item");
    format_button.set_label("ZIP");
    let format_popover = gtk::Popover::new();
    let format_menu = vbox(&["gl-menu"]);
    format_popover.set_child(Some(&format_menu));
    format_button.set_popover(Some(&format_popover));
    format_row.append(&format_label);
    format_row.append(&format_button);
    box_.append(&format_row);

    let note = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .xalign(0.0)
        .visible(false)
        .build();
    note.add_css_class("dim-label");
    box_.append(&note);

    let row = hbox(&[]);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("gl-menu-item");
    let popover_cancel = popover.clone();
    cancel.connect_clicked(move |_| take_down(&popover_cancel));

    let compress = gtk::Button::with_label("Compress");
    compress.add_css_class("gl-menu-item");
    row.append(&cancel);
    row.append(&compress);
    box_.append(&row);
    popover.set_child(Some(&box_));

    let format = Rc::new(std::cell::Cell::new(ArchiveKind::Zip));
    let update: Rc<dyn Fn()> = {
        let entry = entry.clone();
        let note = note.clone();
        let compress = compress.clone();
        let parent = parent.clone();
        let format = format.clone();
        Rc::new(move || {
            let text = entry.text().trim().to_string();
            let kind = format.get();
            let final_name = compress_file_name(&text, kind);
            let problem = if text.is_empty() {
                Some("Enter a name.".to_string())
            } else if !is_valid_name(&final_name) {
                Some("That name can't be used.".to_string())
            } else if std::fs::symlink_metadata(parent.join(&final_name)).is_ok() {
                Some(format!("{final_name} already exists"))
            } else {
                None
            };
            if let Some(problem) = problem {
                note.set_text(&problem);
                note.set_visible(true);
                compress.set_sensitive(false);
            } else {
                note.set_text("");
                note.set_visible(false);
                compress.set_sensitive(true);
            }
        })
    };
    entry.connect_changed({
        let update = update.clone();
        move |_| update()
    });
    update();

    for (kind, label) in [
        (ArchiveKind::Zip, "ZIP"),
        (ArchiveKind::SevenZ, "7z"),
        (ArchiveKind::TarGz, "tar.gz"),
        (ArchiveKind::TarXz, "tar.xz"),
    ] {
        let choice = gtk::Button::with_label(label);
        choice.add_css_class("gl-menu-item");
        let clicked_format = format.clone();
        let clicked_entry = entry.clone();
        let clicked_button = format_button.clone();
        let clicked_popover = format_popover.clone();
        let clicked_update = update.clone();
        choice.connect_clicked(move |_| {
            clicked_format.set(kind);
            clicked_button.set_label(label);
            let renamed = compress_file_name(&clicked_entry.text(), kind);
            clicked_entry.set_text(&renamed);
            let stem = renamed
                .chars()
                .count()
                .saturating_sub(kind.extension().chars().count() + 1);
            clicked_entry.select_region(0, i32::try_from(stem).unwrap_or(i32::MAX));
            clicked_update();
            clicked_popover.popdown();
        });
        format_menu.append(&choice);
    }

    let ui_compress = ui.clone();
    let popover_compress = popover.clone();
    let entry_compress = entry.clone();
    let compress_click = compress.clone();
    let paths_compress = paths.to_vec();
    let format_compress = format.clone();
    compress.connect_clicked(move |_| {
        if !compress_click.get_sensitive() {
            return;
        }
        let name = entry_compress.text().trim().to_string();
        take_down(&popover_compress);
        dispatch_compress(&ui_compress, &paths_compress, name, format_compress.get());
    });

    let compress_enter = compress.clone();
    entry.connect_activate(move |_| {
        if compress_enter.get_sensitive() {
            compress_enter.emit_clicked();
        }
    });

    ui.begin_dialog();
    ui.set_editing(true);
    let ui_closed = ui.clone();
    popover.connect_closed(move |popover| {
        ui_closed.end_dialog();
        ui_closed.set_editing(false);
        if popover.parent().is_some() {
            popover.unparent();
        }
    });
    crate::popup::show_named("compress form", &popover);
    entry.grab_focus();
    entry.select_region(0, i32::try_from(suggested_stem).unwrap_or(i32::MAX));
}

fn dispatch_compress(ui: &Rc<WindowUi>, paths: &[PathBuf], name: String, kind: ArchiveKind) {
    if name.is_empty() {
        crate::log!("fileops", "an empty archive name was ignored");
        return;
    }
    let mut arguments: Vec<(String, String)> = paths
        .iter()
        .map(|path| ("paths".to_string(), path.to_string_lossy().into_owned()))
        .collect();
    arguments.push(("name".to_string(), name));
    arguments.push(("format".to_string(), compress_format(kind).to_string()));
    ui.dispatch(Caller::Ui, Invocation::new("file.compress", arguments));
}

fn compress_format(kind: ArchiveKind) -> &'static str {
    match kind {
        ArchiveKind::SevenZ => "7z",
        ArchiveKind::TarGz => "tar.gz",
        ArchiveKind::TarXz => "tar.xz",
        _ => "zip",
    }
}

/// `Copy To…` / `Move To…`: choose a folder, then run the command with `to=`.
fn choose_folder(ui: &Rc<WindowUi>, command: &'static str, paths: &[PathBuf]) {
    // Extract To… opens on the archive's own folder, even from a row inside
    // the archive whose through-path is not a real folder. Copy To… from such
    // a row runs an extract, so it gets the same start. Move To… keeps the
    // focused folder it always used.
    let archive_folder = paths.first().and_then(|path| {
        fm_core::archive::split_path(path)
            .filter(|(_, inner)| !inner.as_os_str().is_empty())
            .and_then(|(archive, _)| archive.parent().map(Path::to_path_buf))
    });
    let initial = if command == "file.extract" {
        archive_folder.or_else(|| {
            paths
                .first()
                .and_then(|path| path.parent().map(Path::to_path_buf))
        })
    } else if command == "file.copy" {
        archive_folder.or_else(|| ui.focused_folder())
    } else {
        ui.focused_folder()
    };
    let title = match command {
        "file.copy" => "Copy To…",
        "file.extract" => "Extract To…",
        _ => "Move To…",
    };
    let mut builder = gtk::FileDialog::builder().modal(true).title(title);
    if let Some(folder) = &initial {
        builder = builder.initial_folder(&gio::File::for_path(folder));
    }
    let dialog = builder.build();
    let ui_ok = ui.clone();
    let paths = paths.to_vec();
    dialog.select_folder(
        Some(ui.window()),
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(folder) = result else {
                crate::log!("fileops", "{command}: no folder chosen");
                return;
            };
            let Some(folder) = folder.path() else {
                crate::log!("fileops", "{command}: the chosen folder has no path");
                return;
            };
            let mut arguments: Vec<(String, String)> = paths
                .iter()
                .map(|path| ("paths".to_string(), path.to_string_lossy().into_owned()))
                .collect();
            arguments.push(("to".to_string(), folder.to_string_lossy().into_owned()));
            ui_ok.dispatch(Caller::Ui, Invocation::new(command, arguments));
        },
    );
}

/// The administrator tab's irreversible-operation confirmation. It follows
/// the Trash page's destructive dialog: one title, one body naming the count
/// and the first names, a destructive response, and Cancel as the close
/// response.
pub fn confirm_admin(
    ui: &Rc<WindowUi>,
    title: &str,
    body: &str,
    confirm: &str,
    done: Rc<dyn Fn(bool)>,
) {
    let dialog = adw::AlertDialog::new(Some(title), Some(body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("confirm", confirm);
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let answered = Rc::new(std::cell::Cell::new(false));
    let answered_response = answered.clone();
    let done_response = done.clone();
    dialog.connect_response(None, move |_, response| {
        answered_response.set(true);
        done_response(response == "confirm");
    });
    let done_closed = done;
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        let answered = answered.clone();
        let done = done_closed.clone();
        glib::idle_add_local_once(move || {
            if !answered.get() {
                done(false);
            }
        });
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The answer to an interrupted job found at launch (P2bn).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptedAnswer {
    LeaveIt,
    CleanUp,
    Resume,
}

/// The words of an interrupted job: title and body.
pub fn interrupted_text(record: &fm_core::fileops::journal::JobRecord) -> (String, String) {
    use fm_core::fileops::journal::JobKind;
    let (finished, total) = record.progress();
    let title = match (&record.kind, &record.destination) {
        (JobKind::Trash, _) => "A move to the Trash was interrupted".to_string(),
        (kind, Some(to)) => format!(
            "A {} to “{}” was interrupted",
            kind.noun(),
            to.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| to.display().to_string())
        ),
        (kind, None) => format!("A {} was interrupted", kind.noun()),
    };
    let names: Vec<String> = record
        .items
        .iter()
        .filter(|item| item.state.unfinished())
        .filter_map(|item| item.source.file_name())
        .map(|name| format!("“{}”", name.to_string_lossy()))
        .collect();
    let mut left = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > 3 {
        left.push_str(&format!(" and {} more", names.len() - 3));
    }
    let body = format!(
        "{finished} of {total} items finished; not yet: {left}. Resume finishes it. Clean Up \
         removes its unfinished copies; it never touches your originals or finished copies."
    );
    (title, body)
}

/// An interrupted job found at launch: Resume (the default), Clean Up, or
/// Leave It (asked again next launch).
pub fn ask_interrupted(
    ui: &Rc<WindowUi>,
    record: &fm_core::fileops::journal::JobRecord,
    done: Rc<dyn Fn(InterruptedAnswer)>,
) {
    let (title, body) = interrupted_text(record);
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("leave", "Leave It");
    dialog.add_response("clean", "Clean Up");
    dialog.add_response("resume", "Resume");
    dialog.set_response_appearance("resume", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("leave");
    dialog.set_default_response(Some("resume"));
    let answer = Rc::new(std::cell::Cell::new(InterruptedAnswer::LeaveIt));
    let answer_response = answer.clone();
    dialog.connect_response(None, move |_, response| {
        answer_response.set(match response {
            "resume" => InterruptedAnswer::Resume,
            "clean" => InterruptedAnswer::CleanUp,
            _ => InterruptedAnswer::LeaveIt,
        });
    });
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        let (answer, done) = (answer.clone(), done.clone());
        glib::idle_add_local_once(move || done(answer.get()));
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The answer to closing while a job runs (P2bl, P2bn).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAnswer {
    Cancel,
    KeepRunning,
    StopAndClose,
}

/// The words of closing while a job runs: title and body.
pub fn close_job_text(busy: &crate::fileops::BusyJob) -> (String, String) {
    let title = format!("A {} is still running", busy.noun);
    let mut body = match busy.total {
        Some(total) => format!(
            "{} of {} is done.",
            glib::format_size(busy.done),
            glib::format_size(total)
        ),
        None => String::new(),
    };
    if busy.waiting > 0 {
        if !body.is_empty() {
            body.push(' ');
        }
        body.push_str(&format!("{} more waiting.", busy.waiting));
    }
    if !body.is_empty() {
        body.push(' ');
    }
    body.push_str("Keep Running finishes it after the window closes. Stop and Close stops it");
    match busy
        .target
        .as_ref()
        .and_then(|target| target.file_name())
        .map(|name| name.to_string_lossy().into_owned())
    {
        Some(name) => body.push_str(&format!(
            ", and what's in “{name}” from it will be incomplete; it can be resumed next time."
        )),
        None => body.push_str("; it can be resumed next time."),
    }
    (title, body)
}

/// Closing the last window, or quitting, while a job runs: Keep Running
/// (the default), Stop and Close, or Cancel.
pub fn ask_close_during_job(
    ui: &Rc<WindowUi>,
    busy: &crate::fileops::BusyJob,
    done: Rc<dyn Fn(CloseAnswer)>,
) {
    let (title, body) = close_job_text(busy);
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("stop", "Stop and Close");
    dialog.add_response("keep", "Keep Running");
    dialog.set_response_appearance("stop", adw::ResponseAppearance::Destructive);
    dialog.set_response_appearance("keep", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("keep"));
    let answer = Rc::new(std::cell::Cell::new(CloseAnswer::Cancel));
    let answer_response = answer.clone();
    dialog.connect_response(None, move |_, response| {
        answer_response.set(match response {
            "keep" => CloseAnswer::KeepRunning,
            "stop" => CloseAnswer::StopAndClose,
            _ => CloseAnswer::Cancel,
        });
    });
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        let (answer, done) = (answer.clone(), done.clone());
        glib::idle_add_local_once(move || done(answer.get()));
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The answer to the not-enough-space question (P2bl).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceAnswer {
    Cancel,
    OpenTrash,
    Continue,
}

/// The words of the not-enough-space question: title, body and the
/// go-ahead button. `verb` is "copy" or "move".
pub fn space_text(
    short: &fm_core::fileops::space::SpaceShort,
    verb: &str,
) -> (String, String, String) {
    let mut body = format!(
        "This {verb} needs about {}; {} is free.",
        glib::format_size(short.needed),
        glib::format_size(short.free)
    );
    if short.replaced_stays {
        body.push_str(
            " Replacing moves the old items to the Trash on this drive, so they still take up space.",
        );
    }
    let go = match verb {
        "move" => "Move Anyway",
        _ => "Copy Anyway",
    };
    (
        format!("Not enough space on “{}”", short.volume),
        body,
        go.to_string(),
    )
}

/// Not enough space for a copy or move: Cancel (the default), Open Trash, or
/// go ahead anyway (P2bl). Warn, never refuse: free-space figures are
/// estimates on btrfs and network drives.
pub fn ask_space(
    ui: &Rc<WindowUi>,
    short: &fm_core::fileops::space::SpaceShort,
    verb: &str,
    done: Rc<dyn Fn(SpaceAnswer)>,
) {
    let (title, body, go) = space_text(short, verb);
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("trash", "Open Trash");
    dialog.add_response("go", &go);
    dialog.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let answer = Rc::new(std::cell::Cell::new(SpaceAnswer::Cancel));
    let answer_response = answer.clone();
    dialog.connect_response(None, move |_, response| {
        answer_response.set(match response {
            "go" => SpaceAnswer::Continue,
            "trash" => SpaceAnswer::OpenTrash,
            _ => SpaceAnswer::Cancel,
        });
    });
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        // `closed` comes before `response` under `choose` (P2bm).
        let (answer, done) = (answer.clone(), done.clone());
        glib::idle_add_local_once(move || done(answer.get()));
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The words of Delete on a trash folder (P2bl): title and body.
pub fn trash_folder_text(volume: &str, inside: bool) -> (String, String) {
    let title = match inside {
        false => format!("This is the trash on “{volume}”"),
        true => format!("This is inside the trash on “{volume}”"),
    };
    (
        title,
        "Items here are already in the trash. To free their space, open the Trash and delete \
         them permanently or empty it."
            .to_string(),
    )
}

/// Delete on a trash folder or something inside one: an explanation with
/// Cancel and Open Trash, instead of GIO's "Invalid argument" (P2bl).
pub fn explain_trash_folder(
    ui: &Rc<WindowUi>,
    volume: &str,
    inside: bool,
    open_trash: Rc<dyn Fn()>,
) {
    let (title, body) = trash_folder_text(volume, inside);
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("trash", "Open Trash");
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let chosen = Rc::new(std::cell::Cell::new(false));
    let chosen_response = chosen.clone();
    dialog.connect_response(None, move |_, response| {
        chosen_response.set(response == "trash");
    });
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        let (chosen, open_trash) = (chosen.clone(), open_trash.clone());
        glib::idle_add_local_once(move || {
            if chosen.get() {
                open_trash();
            }
        });
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The words of the no-room question (P2bm): deleting copies items from
/// other drives into the Trash on the main drive, and they don't fit.
pub fn no_room_text(names: &[String], needed: u64, free: u64) -> (String, String) {
    let needed = glib::format_size(needed);
    let free = glib::format_size(free);
    let body = match names {
        [one] => format!(
            "Deleting “{one}” copies it to the Trash on your main drive. It needs about \
             {needed}; {free} is free there."
        ),
        _ => format!(
            "Deleting these copies them to the Trash on your main drive. They need about \
             {needed}; {free} is free there."
        ),
    };
    ("Not enough room in the Trash".to_string(), body)
}

/// The second question before Delete Permanently, after the no-room one.
pub fn no_room_confirm_text(names: &[String]) -> String {
    match names {
        [one] => format!("Delete “{one}” permanently?"),
        _ => format!("Delete these {} items permanently?", names.len()),
    }
}

/// No room in the Trash: Cancel (the default) or Delete Permanently, which
/// asks once more. `done(true)` only after both answers. The second question
/// opens after the first one has closed: presented from its response, while
/// the first was still closing, it took no clicks (Broadway, Dec 9).
pub fn confirm_no_room(
    ui: &Rc<WindowUi>,
    names: &[String],
    needed: u64,
    free: u64,
    done: Rc<dyn Fn(bool)>,
) {
    let (title, body) = no_room_text(names, needed, free);
    let second = no_room_confirm_text(names);
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("confirm", "Delete Permanently");
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let chosen = Rc::new(std::cell::Cell::new(false));
    let chosen_response = chosen.clone();
    dialog.connect_response(None, move |_, response| {
        chosen_response.set(response == "confirm");
    });
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        // `choose` emits `closed` before `response` (observed, Dec 9), so
        // read the answer on the next turn of the main loop.
        let (ui, chosen, second, done) = (
            ui_closed.clone(),
            chosen.clone(),
            second.clone(),
            done.clone(),
        );
        glib::idle_add_local_once(move || {
            if chosen.get() {
                confirm_admin(&ui, &second, "This can't be undone.", "Delete", done);
            } else {
                done(false);
            }
        });
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The permanent-delete confirmation for an administrator tab. The count,
/// the first names and the word "permanently" are always present.
pub fn confirm_admin_delete(ui: &Rc<WindowUi>, names: &[String], done: Rc<dyn Fn(bool)>) {
    let shown: Vec<&str> = names.iter().take(3).map(String::as_str).collect();
    let mut listed = shown.join(", ");
    if names.len() > shown.len() {
        listed.push_str(&format!(" and {} more", names.len() - shown.len()));
    }
    if listed.is_empty() {
        listed = "these items".to_string();
    }
    confirm_admin(
        ui,
        &format!("Permanently delete {} item(s)?", names.len().max(1)),
        &format!(
            "{listed} will be deleted permanently. This cannot be undone and does not use the Trash."
        ),
        "Delete Permanently",
        done,
    );
}

/// One dialog per conflict, in the plan's order. "Apply this decision to all
/// files" answers every remaining conflict; Cancel runs nothing.
pub fn show_conflicts(ui: &Rc<WindowUi>, flow: ConflictFlow, done: ConflictDone) {
    present_conflict(ui, Rc::new(std::cell::RefCell::new(flow)), done);
}

fn present_conflict(
    ui: &Rc<WindowUi>,
    state: Rc<std::cell::RefCell<ConflictFlow>>,
    done: ConflictDone,
) {
    let Some(question) = state.borrow().question() else {
        done(state.borrow().decisions());
        return;
    };

    let mut body = format!(
        "A file or folder with this name already exists in the target folder. ({} of {})",
        question.position, question.total
    );
    if let Some(why) = &question.no_replace {
        body.push_str(&format!("\n\n{why}"));
    }
    let dialog = adw::AlertDialog::new(
        Some(&format!("“{}” already exists", question.name)),
        Some(&body),
    );
    dialog.add_css_class("gimbal-look");
    dialog.add_response("skip", "Skip");
    dialog.add_response("keep-both", "Keep Both");
    if question.no_replace.is_none() {
        dialog.add_response("replace", "Replace");
        dialog.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
    }
    dialog.add_response("cancel", "Cancel");
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("skip"));

    let apply = question.apply_all.then(|| {
        let check = gtk::CheckButton::with_label("Apply this decision to all files");
        check.add_css_class("gl-conflict-apply");
        dialog.set_extra_child(Some(&check));
        check
    });

    ui.begin_dialog();
    let ui_response = ui.clone();
    let ui_closed = ui.clone();
    let item = question.item.clone();
    let name = question.name.clone();
    let position = question.position;
    let state_response = state.clone();
    let done_response = done.clone();
    let answered = Rc::new(std::cell::Cell::new(false));
    let answered_response = answered.clone();
    dialog.connect_response(None, move |_, response| {
        answered_response.set(true);
        let decision = match response {
            "keep-both" => Decision::KeepBoth,
            "replace" => Decision::Replace,
            "cancel" => Decision::Cancel,
            _ => Decision::Skip,
        };
        let apply_to_all = apply.as_ref().is_some_and(|check| check.is_active());
        if decision == Decision::Replace && state_response.borrow().is_admin() {
            // An administrator overwrite asks once more. The conflict dialog
            // closes; the confirmation's answer either records Replace or
            // shows the same question again.
            let ui_confirm = ui_response.clone();
            let state_confirm = state_response.clone();
            let done_confirm = done_response.clone();
            let item_confirm = item.clone();
            let name_confirm = name.clone();
            let ui_inner = ui_confirm.clone();
            let state_inner = state_confirm.clone();
            let done_inner = done_confirm.clone();
            confirm_admin(
                &ui_confirm,
                "Replace the existing item?",
                &format!("“{name_confirm}” already exists and will be replaced permanently."),
                "Replace",
                Rc::new(move |confirmed| {
                    if confirmed {
                        crate::log!(
                            "fileops",
                            "decision {position} {name_confirm}: Replace confirmed"
                        );
                        let next = state_confirm.borrow_mut().answer(
                            &item_confirm,
                            Decision::Replace,
                            apply_to_all,
                        );
                        if next.is_some() {
                            present_conflict(&ui_inner, state_inner.clone(), done_inner.clone());
                        } else {
                            done_inner(state_confirm.borrow().decisions());
                        }
                    } else {
                        present_conflict(&ui_inner, state_inner.clone(), done_inner.clone());
                    }
                }),
            );
            return;
        }
        crate::log!(
            "fileops",
            "decision {position} {name}: {decision:?} (apply to all: {apply_to_all})"
        );
        let next = state_response
            .borrow_mut()
            .answer(&item, decision, apply_to_all);
        if next.is_some() {
            present_conflict(&ui_response, state_response.clone(), done_response.clone());
        } else {
            done_response(state_response.borrow().decisions());
        }
    });
    let state_closed = state.clone();
    let done_closed = done.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        // A window closed underneath an unanswered dialog must not leave the
        // worker waiting forever: cancel this question. libadwaita emits
        // `closed` *before* `response` when a button is clicked
        // (adw-alert-dialog.c:278-279), so check from an idle, after the
        // response handler has run (Claude's P2k review: every answer was
        // being turned into Cancel).
        let answered = answered.clone();
        let state_closed = state_closed.clone();
        let done_closed = done_closed.clone();
        glib::idle_add_local_once(move || {
            if answered.get() {
                return;
            }
            let mut flow = state_closed.borrow_mut();
            if let Some(question) = flow.question() {
                crate::log!(
                    "fileops",
                    "conflict dialog closed without an answer; cancelling {}",
                    question.name
                );
                flow.answer(&question.item, Decision::Cancel, false);
            }
            done_closed(flow.decisions());
        });
    });
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The line a wrong password shows under the entry.
pub const WRONG_PASSWORD: &str = "That password didn't work.";

/// The dialog's two states, independent of GTK: a first attempt, and the
/// retry after a wrong password. Cancel is the caller's `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordPromptState {
    pub wrong: bool,
}

impl PasswordPromptState {
    pub fn first() -> Self {
        Self { wrong: false }
    }

    pub fn retry() -> Self {
        Self { wrong: true }
    }

    pub fn line(&self) -> Option<&'static str> {
        self.wrong.then_some(WRONG_PASSWORD)
    }
}

/// The dialog's title: the archive's own name.
pub fn password_title(archive: &Path) -> String {
    let name = archive
        .file_name()
        .unwrap_or(archive.as_os_str())
        .to_string_lossy();
    format!("{name} is password-protected")
}

/// Ask for an archive password. A wrong attempt closes this form and the
/// caller opens it again with `wrong`, so the entry is selected and the line
/// shows; Cancel, Escape or a click outside answers `None` and nothing is
/// remembered.
///
/// It is a popover on the main window, like the Rename and Compress forms,
/// not a separate modal window. (Kyle's P2bi live run: with Mango's
/// focus-follows-mouse, a modal `gtk::Window` lost keyboard focus to the main
/// window under the pointer; the main window ignores input while a modal is
/// open, and the prompt could sit behind it, so neither took input. An
/// `AdwDialog` would fall back to the same separate window in the "Desktop's
/// title bar" mode, whose window is a plain `gtk::ApplicationWindow`.) A
/// popover belongs to the main window's surface and holds the keyboard while
/// it is open, in both title-bar modes.
pub fn prompt_password(
    ui: &Rc<WindowUi>,
    archive: &Path,
    wrong: bool,
    done: Rc<dyn Fn(Option<fm_core::archive::Password>)>,
) {
    let Some(anchor) = prompt_anchor(ui.window()) else {
        done(None);
        return;
    };
    // Centred near the top third of the window, whatever opened the prompt
    // (a menu, a double-click, a drag start or a job's retry).
    let at = (
        f64::from(anchor.width()) / 2.0,
        f64::from(anchor.height()) / 3.0,
    );
    let popover = popover_at(&anchor, Some(at));
    let title = password_title(archive);

    let content = vbox(&["gl-menu"]);
    let heading = gtk::Label::builder()
        .label(&title)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .wrap(true)
        .build();
    heading.add_css_class("gl-menu-item");
    let entry = gtk::PasswordEntry::new();
    entry.set_show_peek_icon(true);
    entry.set_placeholder_text(Some("Password"));
    let state = if wrong {
        PasswordPromptState::retry()
    } else {
        PasswordPromptState::first()
    };
    let error = gtk::Label::builder()
        .label(WRONG_PASSWORD)
        .halign(gtk::Align::Start)
        .xalign(0.0)
        .wrap(true)
        .visible(state.line().is_some())
        .build();
    error.add_css_class("dim-label");

    let buttons = hbox(&[]);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("gl-menu-item");
    let unlock = gtk::Button::with_label("Unlock");
    unlock.add_css_class("gl-menu-item");
    buttons.append(&cancel);
    buttons.append(&unlock);

    content.append(&heading);
    content.append(&entry);
    content.append(&error);
    content.append(&buttons);
    popover.set_child(Some(&content));

    ui.begin_dialog();
    ui.set_editing(true);
    let answered = Rc::new(std::cell::Cell::new(false));

    // The first answer wins; closing the popover afterwards (or a click
    // outside, which closes it) is then a no-op.
    let finish = {
        let answered = answered.clone();
        let done = done.clone();
        let popover = popover.clone();
        Rc::new(move |answer: Option<fm_core::archive::Password>| {
            if answered.replace(true) {
                return;
            }
            take_down(&popover);
            done(answer);
        })
    };

    let unlock_finish = finish.clone();
    let unlock_entry = entry.clone();
    unlock.connect_clicked(move |_| {
        let password = fm_core::archive::Password::new(unlock_entry.text().as_str());
        unlock_finish(Some(password));
    });
    let enter_finish = finish.clone();
    let enter_entry = entry.clone();
    entry.connect_activate(move |_| {
        let password = fm_core::archive::Password::new(enter_entry.text().as_str());
        enter_finish(Some(password));
    });
    let cancel_finish = finish.clone();
    cancel.connect_clicked(move |_| cancel_finish(None));

    // Escape and a click outside close the popover through GTK; both are a
    // Cancel. `closed` also releases the hotkey block exactly once.
    let ui_closed = ui.clone();
    let closed_finish = finish.clone();
    popover.connect_closed(move |popover| {
        ui_closed.end_dialog();
        ui_closed.set_editing(false);
        closed_finish(None);
        if popover.parent().is_some() {
            popover.unparent();
        }
    });

    crate::popup::show_named("password prompt", &popover);
    entry.grab_focus();
    if wrong {
        entry.select_region(0, -1);
    }
}

/// The details behind a status summary: each failed item and its message.
pub fn show_details(ui: &Rc<WindowUi>, text: &str) {
    let dialog = adw::AlertDialog::new(Some("File operation details"), Some(text));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("close", "Close");
    dialog.set_default_response(Some("close"));
    dialog.set_close_response("close");
    ui.begin_dialog();
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| ui_closed.end_dialog());
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The widget a window-wide popover hangs off: the window's own content box.
///
/// Not `window.child()`: on an `AdwApplicationWindow` (Gimbal's title bar)
/// that is libadwaita's `AdwDialogHost`, whose `size_allocate` gives every
/// child, a popover included, the whole window's size and never calls
/// `gtk_popover_present` (libadwaita-1.9.1:src/adw-dialog-host.c:341). After
/// the next reallocation the prompt was laid out window-wide inside its small
/// surface, cut off on the right with its buttons out of sight (Kyle, Nov 30).
/// A plain box allocates popovers through its layout manager
/// (gtk-4.22.4:gtk/gtklayoutmanager.c:363).
fn prompt_anchor(window: &gtk::ApplicationWindow) -> Option<gtk::Widget> {
    match window.downcast_ref::<adw::ApplicationWindow>() {
        Some(adw_window) => adw_window.content(),
        None => window.child(),
    }
}

fn popover_at(anchor: &gtk::Widget, at: Option<(f64, f64)>) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.set_parent(anchor);
    if let Some((x, y)) = at {
        popover.set_pointing_to(Some(&gdk::Rectangle::new(
            x.round() as i32,
            y.round() as i32,
            1,
            1,
        )));
    }
    popover
}

fn take_down(popover: &gtk::Popover) {
    crate::popup::popdown(popover);
    if popover.parent().is_some() {
        popover.unparent();
    }
}

fn close_on_closed(popover: &gtk::Popover) {
    popover.connect_closed(|popover| {
        if popover.parent().is_some() {
            popover.unparent();
        }
    });
}

fn hbox(classes: &[&str]) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    for class in classes {
        box_.add_css_class(class);
    }
    box_
}

fn vbox(classes: &[&str]) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
    for class in classes {
        box_.add_css_class(class);
    }
    box_
}

// --- P2bs: a job that can't finish, and the administrator choices ---------

use fm_core::fileops::access::{Blocked, Choice, JobKind};

/// The answer to the blocked-job dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessAnswer {
    Cancel,
    ShowFile,
    Choice(Choice),
}

fn count_words(count: u64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

fn quoted_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    format!("\u{201c}{name}\u{201d}")
}

/// What the job is about: one item's quoted name, or "N items".
fn subject(blocked: &Blocked) -> String {
    let paths = request_paths(&blocked.request);
    match paths.as_slice() {
        [one] => quoted_name(one),
        _ => count_words(paths.len() as u64, "item", "items"),
    }
}

/// The selected paths of the job a report is about.
pub fn request_paths(request: &fm_core::fileops::Request) -> Vec<PathBuf> {
    use fm_core::fileops::Request;
    match request {
        Request::Trash { paths, .. }
        | Request::Copy { paths, .. }
        | Request::Move { paths, .. }
        | Request::DeletePermanent { paths, .. } => paths.clone(),
        _ => Vec::new(),
    }
}

/// The blocked-job dialog's title and body. `owner_name` turns a uid into
/// words ("root"); tests pass their own.
pub fn access_text(blocked: &Blocked, owner_name: &dyn Fn(u32) -> String) -> (String, String) {
    let what = subject(blocked);
    let title = match blocked.kind {
        JobKind::Trash => format!("Can\u{2019}t move {what} to the Trash"),
        JobKind::Copy => format!("Can\u{2019}t copy {what}"),
        JobKind::Move => format!("Can\u{2019}t move {what}"),
        JobKind::DeletePermanent => format!("Can\u{2019}t delete {what}"),
    };
    let verb = match blocked.kind {
        JobKind::Copy => "read",
        JobKind::DeletePermanent => "remove",
        JobKind::Trash | JobKind::Move => "read or remove",
    };
    let owners = blocked.owners();
    let others: Vec<u32> = owners
        .iter()
        .copied()
        .filter(|owner| *owner != blocked.uid)
        .collect();
    let problems = blocked.problems();
    let mut body = String::new();
    if problems > 0 {
        let count = count_words(problems, "item", "items");
        let inside = if request_paths(&blocked.request).len() == 1 {
            " in it"
        } else {
            ""
        };
        let (are, belong, them) = if problems == 1 {
            ("is", "belongs", "it")
        } else {
            ("are", "belong", "them")
        };
        body = match others.as_slice() {
            [] => format!("{count}{inside} {are} set so that you can\u{2019}t {verb} {them}"),
            [owner] if owners.len() == 1 => format!(
                "{count}{inside} {belong} to {}, and you aren\u{2019}t allowed to {verb} {them}",
                owner_name(*owner)
            ),
            _ => format!("You aren\u{2019}t allowed to {verb} {count}{inside}"),
        };
        if let Some(first) = first_example(blocked) {
            body.push_str(&format!(", for example {first}"));
        }
        body.push('.');
    }
    if let Some(item) = blocked.items.iter().find(|item| item.parent_locked) {
        let owner = item
            .parent_owner
            .map(owner_name)
            .unwrap_or_else(|| "another user".to_string());
        if !body.is_empty() {
            body.push(' ');
        }
        body.push_str(&format!(
            "{} is in a folder that belongs to {owner}, so it can\u{2019}t be taken out of there.",
            quoted_name(&item.path)
        ));
    }
    if blocked.no_owners {
        body.push_str(
            " This drive doesn\u{2019}t keep file owners, so Gimbal can\u{2019}t make them yours.",
        );
    }
    if let Some(refusal) = &blocked.refused {
        body.push(' ');
        body.push_str(refusal);
    }
    body.push_str(" Nothing was changed.");
    (title, body.trim_start().to_string())
}

/// The first problem path, shown from inside its selected item.
fn first_example(blocked: &Blocked) -> Option<String> {
    blocked.items.iter().find_map(|item| {
        let (path, _) = item.first.first()?;
        let shown = match path.strip_prefix(&item.path) {
            Ok(inner) if !inner.as_os_str().is_empty() => inner.display().to_string(),
            _ => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
        };
        Some(format!("\u{201c}{shown}\u{201d}"))
    })
}

/// A choice's button.
pub fn choice_label(choice: Choice) -> &'static str {
    match choice {
        // Short enough for a narrow tiled window; the job goes on after.
        Choice::LetMeOpen => "Let Me Open Them",
        Choice::MakeMine => "Make Mine\u{2026}",
        Choice::CopyAsAdmin => "Copy as Administrator\u{2026}",
        Choice::CopyInstead => "Copy Instead",
        Choice::DeleteAsAdmin => "Delete as Administrator\u{2026}",
        Choice::SkipThose => "Skip Those",
    }
}

fn choice_id(choice: Choice) -> &'static str {
    match choice {
        Choice::LetMeOpen => "let-me-open",
        Choice::MakeMine => "make-mine",
        Choice::CopyAsAdmin => "copy-as-admin",
        Choice::CopyInstead => "copy-instead",
        Choice::DeleteAsAdmin => "delete-as-admin",
        Choice::SkipThose => "skip-those",
    }
}

/// The blocked-job dialog (P2bs): Cancel (the default), Show File, then the
/// report's choices. Nothing has been written when it shows.
pub fn ask_access(ui: &Rc<WindowUi>, blocked: &Blocked, done: Rc<dyn Fn(AccessAnswer)>) {
    let (title, body) = access_text(blocked, &fm_core::fileops::access::owner_words);
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("cancel", "Cancel");
    if blocked.first_path().is_some() {
        dialog.add_response("show", "Show File");
    }
    let choices = blocked.choices();
    for choice in &choices {
        dialog.add_response(choice_id(*choice), choice_label(*choice));
        if *choice == Choice::DeleteAsAdmin {
            dialog
                .set_response_appearance(choice_id(*choice), adw::ResponseAppearance::Destructive);
        }
    }
    // Up to five buttons with long labels: the wide layout gives them room
    // (they still stack when they don't fit side by side).
    dialog.set_prefer_wide_layout(true);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let answer = Rc::new(std::cell::Cell::new(AccessAnswer::Cancel));
    let answer_response = answer.clone();
    dialog.connect_response(None, move |_, response| {
        answer_response.set(match response {
            "show" => AccessAnswer::ShowFile,
            other => choices
                .iter()
                .find(|choice| choice_id(**choice) == other)
                .map(|choice| AccessAnswer::Choice(*choice))
                .unwrap_or(AccessAnswer::Cancel),
        });
    });
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        let (answer, done) = (answer.clone(), done.clone());
        glib::idle_add_local_once(move || done(answer.get()));
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

/// The confirmation before a choice that asks for the password: title, body
/// and the go-ahead button, or `None` for a choice that needs none. `me` is
/// the user's name.
pub fn confirm_text(
    choice: Choice,
    blocked: &Blocked,
    me: &str,
    owner_name: &dyn Fn(u32) -> String,
) -> Option<(String, String, String)> {
    let what = subject(blocked);
    let password = "You may be asked for your password.";
    match choice {
        Choice::MakeMine => {
            let others: Vec<u32> = blocked
                .owners()
                .into_iter()
                .filter(|owner| *owner != blocked.uid)
                .collect();
            let whose = match others.as_slice() {
                [owner] => owner_name(*owner),
                _ => "other users".to_string(),
            };
            let count: u64 = blocked.items.iter().map(|item| item.others_own).sum();
            let then = match (&blocked.kind, &blocked.request) {
                (JobKind::Move, fm_core::fileops::Request::Move { to, .. }) => {
                    format!("move it to {}", quoted_name(to))
                }
                _ => "move it to the Trash".to_string(),
            };
            Some((
                format!("Make {what} yours?"),
                format!(
                    "{} in it belong to {whose}. Gimbal will change them to belong to {me}, \
                     then {then}. This can\u{2019}t be undone with Undo. {password}",
                    count_words(count.max(1), "item", "items")
                ),
                "Make Mine".to_string(),
            ))
        }
        Choice::CopyAsAdmin => Some((
            "Copy as administrator?".to_string(),
            format!("The copies will belong to you; the originals stay as they are. {password}"),
            "Copy".to_string(),
        )),
        Choice::DeleteAsAdmin => {
            let at_least = if blocked.partial { "At least " } else { "" };
            let size = glib::format_size(blocked.bytes);
            Some((
                format!("Permanently delete {what}?"),
                format!(
                    "{at_least}{size} in {} and {}. It won\u{2019}t go to the Trash and \
                     can\u{2019}t be undone. {password}",
                    count_words(blocked.files, "file", "files"),
                    count_words(blocked.folders, "folder", "folders")
                ),
                "Delete Permanently".to_string(),
            ))
        }
        Choice::LetMeOpen | Choice::CopyInstead | Choice::SkipThose => None,
    }
}

/// A confirmation with Cancel (the default) and `go`; `done(true)` only on go.
pub fn confirm_access(
    ui: &Rc<WindowUi>,
    (title, body, go): (String, String, String),
    destructive: bool,
    done: Rc<dyn Fn(bool)>,
) {
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_css_class("gimbal-look");
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("go", &go);
    dialog.set_response_appearance(
        "go",
        if destructive {
            adw::ResponseAppearance::Destructive
        } else {
            adw::ResponseAppearance::Suggested
        },
    );
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let chosen = Rc::new(std::cell::Cell::new(false));
    let chosen_response = chosen.clone();
    dialog.connect_response(None, move |_, response| {
        chosen_response.set(response == "go");
    });
    let ui_closed = ui.clone();
    dialog.connect_closed(move |_| {
        ui_closed.end_dialog();
        let (chosen, done) = (chosen.clone(), done.clone());
        glib::idle_add_local_once(move || done(chosen.get()));
    });
    ui.begin_dialog();
    dialog.choose(Some(ui.window()), None::<&gio::Cancellable>, |_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    // P2bs ---------------------------------------------------------------

    use fm_core::fileops::access::{ItemAccess, Problem};

    fn cosmic(kind: JobKind) -> Blocked {
        let item = PathBuf::from("/mnt/WD-Blue-SSD/01.) Cosmic OS Backup");
        let request = match kind {
            JobKind::Trash => fm_core::fileops::Request::Trash {
                paths: vec![item.clone()],
                scope: fm_core::admin::Scope::User,
            },
            JobKind::Copy => fm_core::fileops::Request::Copy {
                paths: vec![item.clone()],
                to: PathBuf::from("/home/kyle/Backup"),
                scope: fm_core::admin::Scope::User,
                target_scope: fm_core::admin::Scope::User,
                helper: false,
            },
            JobKind::Move => fm_core::fileops::Request::Move {
                paths: vec![item.clone()],
                to: PathBuf::from("/home/kyle/Backup"),
                scope: fm_core::admin::Scope::User,
                target_scope: fm_core::admin::Scope::User,
            },
            JobKind::DeletePermanent => fm_core::fileops::Request::DeletePermanent {
                paths: vec![item.clone()],
                scope: fm_core::admin::Scope::User,
                helper: false,
            },
        };
        Blocked {
            kind,
            request,
            items: vec![ItemAccess {
                path: item.clone(),
                files: 90_747,
                folders: 9_252,
                bytes: 275_000_000_000,
                problems: 95_848,
                first: vec![(
                    item.join("Documents/Documents/kyleos-build/build/gimbal-gateb.raw"),
                    Problem::CantRead,
                )],
                owners: [0].into_iter().collect(),
                parent_locked: false,
                parent_owner: None,
                others_own: 95_848,
            }],
            clean: Vec::new(),
            uid: 1000,
            no_owners: false,
            refused: None,
            bytes: 275_000_000_000,
            files: 90_747,
            folders: 9_252,
            partial: false,
        }
    }

    fn names(uid: u32) -> String {
        match uid {
            0 => "root".to_string(),
            1000 => "kyle".to_string(),
            other => format!("uid {other}"),
        }
    }

    #[test]
    fn the_blocked_dialog_says_who_owns_what_and_that_nothing_changed() {
        let (title, body) = access_text(&cosmic(JobKind::Trash), &names);
        assert_eq!(
            title,
            "Can\u{2019}t move \u{201c}01.) Cosmic OS Backup\u{201d} to the Trash"
        );
        assert_eq!(
            body,
            "95848 items in it belong to root, and you aren\u{2019}t allowed to read or remove them, \
             for example \u{201c}Documents/Documents/kyleos-build/build/gimbal-gateb.raw\u{201d}. \
             Nothing was changed."
        );
        let (title, body) = access_text(&cosmic(JobKind::Copy), &names);
        assert_eq!(
            title,
            "Can\u{2019}t copy \u{201c}01.) Cosmic OS Backup\u{201d}"
        );
        assert!(
            body.contains("you aren\u{2019}t allowed to read them"),
            "{body}"
        );

        // The user's own locked files.
        let mut own = cosmic(JobKind::Trash);
        own.items[0].owners = [1000].into_iter().collect();
        let (_, body) = access_text(&own, &names);
        assert!(
            body.starts_with("95848 items in it are set so that you can\u{2019}t"),
            "{body}"
        );

        // One locked file of the user's own.
        let mut one = cosmic(JobKind::Trash);
        one.items[0].owners = [1000].into_iter().collect();
        one.items[0].problems = 1;
        let (_, body) = access_text(&one, &names);
        assert!(
            body.starts_with("1 item in it is set so that you can\u{2019}t read or remove it,"),
            "{body}"
        );

        // A locked folder around the item.
        let mut locked = cosmic(JobKind::Move);
        locked.items[0].problems = 0;
        locked.items[0].first.clear();
        locked.items[0].owners.clear();
        locked.items[0].parent_locked = true;
        locked.items[0].parent_owner = Some(0);
        let (_, body) = access_text(&locked, &names);
        assert_eq!(
            body,
            "\u{201c}01.) Cosmic OS Backup\u{201d} is in a folder that belongs to root, so it \
             can\u{2019}t be taken out of there. Nothing was changed."
        );
        assert_eq!(locked.choices(), [Choice::CopyInstead]);
    }

    #[test]
    fn the_confirmations_name_sizes_owners_and_the_password() {
        let blocked = cosmic(JobKind::Trash);
        let (title, body, go) = confirm_text(Choice::MakeMine, &blocked, "kyle", &names).unwrap();
        assert_eq!(title, "Make \u{201c}01.) Cosmic OS Backup\u{201d} yours?");
        assert!(body.starts_with("95848 items in it belong to root. Gimbal will change them to belong to kyle, then move it to the Trash."), "{body}");
        assert!(body.contains("can\u{2019}t be undone with Undo"));
        assert!(body.ends_with("You may be asked for your password."));
        assert_eq!(go, "Make Mine");

        let (_, body, _) =
            confirm_text(Choice::MakeMine, &cosmic(JobKind::Move), "kyle", &names).unwrap();
        assert!(
            body.contains("then move it to \u{201c}Backup\u{201d}"),
            "{body}"
        );

        let (title, body, go) =
            confirm_text(Choice::DeleteAsAdmin, &blocked, "kyle", &names).unwrap();
        assert_eq!(
            title,
            "Permanently delete \u{201c}01.) Cosmic OS Backup\u{201d}?"
        );
        // GLib's sizes use a no-break space between number and unit.
        let body = body.replace('\u{a0}', " ");
        assert!(
            body.starts_with("275.0 GB in 90747 files and 9252 folders."),
            "{body}"
        );
        assert!(body.contains("won\u{2019}t go to the Trash"));
        assert_eq!(go, "Delete Permanently");
        let mut partial = blocked.clone();
        partial.partial = true;
        let (_, body, _) = confirm_text(Choice::DeleteAsAdmin, &partial, "kyle", &names).unwrap();
        assert!(
            body.replace('\u{a0}', " ").starts_with("At least 275.0 GB"),
            "{body}"
        );

        let (title, body, go) =
            confirm_text(Choice::CopyAsAdmin, &cosmic(JobKind::Copy), "kyle", &names).unwrap();
        assert_eq!(title, "Copy as administrator?");
        assert!(body.starts_with("The copies will belong to you; the originals stay as they are."));
        assert_eq!(go, "Copy");

        for choice in [Choice::LetMeOpen, Choice::CopyInstead, Choice::SkipThose] {
            assert!(confirm_text(choice, &blocked, "kyle", &names).is_none());
        }
    }

    #[test]
    fn every_choice_has_a_label_and_a_distinct_response() {
        let all = [
            Choice::LetMeOpen,
            Choice::MakeMine,
            Choice::CopyAsAdmin,
            Choice::CopyInstead,
            Choice::DeleteAsAdmin,
            Choice::SkipThose,
        ];
        let ids: std::collections::HashSet<&str> = all.iter().map(|c| choice_id(*c)).collect();
        assert_eq!(ids.len(), all.len());
        assert!(!ids.contains("cancel") && !ids.contains("show"));
        assert!(all.iter().all(|choice| !choice_label(*choice).is_empty()));
    }

    #[test]
    fn the_space_question_says_why_and_what_replace_does() {
        let short = fm_core::fileops::space::SpaceShort {
            needed: 180_000_000_000,
            free: 65_000_000_000,
            volume: "Nvme-Storage-1".to_string(),
            replaced_stays: false,
        };
        let (title, body, go) = space_text(&short, "copy");
        assert_eq!(title, "Not enough space on “Nvme-Storage-1”");
        assert_eq!(
            body,
            "This copy needs about 180.0\u{a0}GB; 65.0\u{a0}GB is free."
        );
        assert_eq!(go, "Copy Anyway");
        let stays = fm_core::fileops::space::SpaceShort {
            replaced_stays: true,
            ..short
        };
        let (_, body, go) = space_text(&stays, "move");
        assert!(body.ends_with("so they still take up space."), "{body}");
        assert_eq!(go, "Move Anyway");
    }

    #[test]
    fn a_trash_folder_explains_itself() {
        assert_eq!(
            trash_folder_text("Nvme-Storage-1", false).0,
            "This is the trash on “Nvme-Storage-1”"
        );
        assert_eq!(
            trash_folder_text("your main drive", true).0,
            "This is inside the trash on “your main drive”"
        );
    }

    #[test]
    fn the_close_question_names_the_job() {
        let busy = crate::fileops::BusyJob {
            id: 4,
            noun: "copy",
            done: 2_000_000_000,
            total: Some(8_000_000_000),
            target: Some(std::path::PathBuf::from("/mnt/drive/Backups")),
            waiting: 2,
        };
        let (title, body) = close_job_text(&busy);
        assert_eq!(title, "A copy is still running");
        assert!(
            body.starts_with("2.0\u{a0}GB of 8.0\u{a0}GB is done. 2 more waiting."),
            "{body}"
        );
        assert!(body.contains("“Backups”"), "{body}");
        assert!(body.ends_with("it can be resumed next time."), "{body}");
    }

    #[test]
    fn an_interrupted_job_says_how_far_it_got() {
        use fm_core::fileops::journal::{ItemState, JobItem, JobKind, JobRecord};
        let mut record = JobRecord::new(
            JobKind::Copy,
            Some(std::path::PathBuf::from("/mnt/drive/Backups")),
            vec![
                JobItem::new("/home/k/a".into(), None),
                JobItem::new("/home/k/b".into(), None),
                JobItem::new("/home/k/c".into(), None),
            ],
        );
        record.items[0].state = ItemState::Done;
        record.items[1].state = ItemState::Copying;
        let (title, body) = interrupted_text(&record);
        assert_eq!(title, "A copy to “Backups” was interrupted");
        assert!(
            body.starts_with("1 of 3 items finished; not yet: “b”, “c”."),
            "{body}"
        );
        let trash = JobRecord::new(JobKind::Trash, None, Vec::new());
        assert_eq!(
            interrupted_text(&trash).0,
            "A move to the Trash was interrupted"
        );
    }

    #[test]
    fn the_no_room_question_names_the_sizes() {
        let one = vec!["Videos".to_string()];
        let (title, body) = no_room_text(&one, 300_000_000_000, 20_000_000_000);
        assert_eq!(title, "Not enough room in the Trash");
        assert_eq!(
            body,
            "Deleting “Videos” copies it to the Trash on your main drive. It needs about \
             300.0\u{a0}GB; 20.0\u{a0}GB is free there."
        );
        assert_eq!(no_room_confirm_text(&one), "Delete “Videos” permanently?");
        let two = vec!["a".to_string(), "b".to_string()];
        assert!(
            no_room_text(&two, 1, 0)
                .1
                .starts_with("Deleting these copies them")
        );
        assert_eq!(
            no_room_confirm_text(&two),
            "Delete these 2 items permanently?"
        );
    }

    #[test]
    fn the_rename_entry_keeps_the_extension_and_selects_the_stem() {
        assert_eq!(
            rename_prefill(Path::new("/tmp/a.txt")),
            ("a.txt".to_string(), 1)
        );
        assert_eq!(
            rename_prefill(Path::new("/tmp/archive.tar.gz")),
            ("archive.tar.gz".to_string(), 11)
        );
        assert_eq!(
            rename_prefill(Path::new("/tmp/.bashrc")),
            (".bashrc".to_string(), 7)
        );
        assert_eq!(
            rename_prefill(Path::new("/tmp/Notes")),
            ("Notes".to_string(), 5)
        );
        assert_eq!(
            rename_prefill(Path::new("/tmp/résumé.pdf")),
            ("résumé.pdf".to_string(), 6)
        );
    }

    #[test]
    fn the_password_dialog_names_the_archive_and_only_warns_after_a_retry() {
        assert_eq!(
            password_title(Path::new("/tmp/photos.zip")),
            "photos.zip is password-protected"
        );
        assert_eq!(PasswordPromptState::first().line(), None);
        assert_eq!(
            PasswordPromptState::retry().line(),
            Some("That password didn't work.")
        );
    }

    /// Kyle's Nov 30 report: under Gimbal's title bar the password prompt was
    /// cut off on the right. A real GTK process with scratch XDG dirs shows a
    /// popover from `prompt_anchor` on both window types, reallocates the
    /// window, and checks the popover keeps its own size.
    #[test]
    fn real_prompt_popover_keeps_its_size_after_a_reallocation() {
        let scratch = std::env::temp_dir().join(format!(
            "gimbal-p2bi-prompt-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        for dir in ["config", "state", "data"] {
            std::fs::create_dir_all(scratch.join(dir)).expect("scratch dir");
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "fileops::dialogs::tests::real_prompt_popover_keeps_its_size_after_a_reallocation_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_CONFIG_HOME", scratch.join("config"))
            .env("XDG_STATE_HOME", scratch.join("state"))
            .env("XDG_DATA_HOME", scratch.join("data"))
            .output()
            .expect("the real prompt regression");
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            output.status.success(),
            "the real prompt regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the inner prompt regression did not run"
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess prompt regression"]
    fn real_prompt_popover_keeps_its_size_after_a_reallocation_inner() {
        gtk::init().expect("the prompt regression needs a GTK display");
        adw::init().expect("libadwaita init");
        let pump = |millis: u64| {
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(millis);
            while std::time::Instant::now() < deadline {
                while context.iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let windows: [gtk::ApplicationWindow; 2] = [
            adw::ApplicationWindow::builder().build().upcast(),
            gtk::ApplicationWindow::builder().build(),
        ];
        for window in windows {
            let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
            match window.downcast_ref::<adw::ApplicationWindow>() {
                Some(adw_window) => adw_window.set_content(Some(&root)),
                None => window.set_child(Some(&root)),
            }
            window.set_default_size(900, 600);
            window.present();
            pump(200);

            let anchor = prompt_anchor(&window).expect("an anchor");
            assert_eq!(anchor, root.clone().upcast::<gtk::Widget>());
            let popover = popover_at(
                &anchor,
                Some((
                    f64::from(anchor.width()) / 2.0,
                    f64::from(anchor.height()) / 3.0,
                )),
            );
            popover.set_child(Some(&gtk::PasswordEntry::new()));
            popover.popup();
            pump(200);
            // What used to stretch the prompt: any later window allocation.
            window.set_default_size(1000, 650);
            if let Some(child) = window.child() {
                child.queue_allocate();
            }
            pump(300);

            let (_, natural, _, _) = popover.measure(gtk::Orientation::Horizontal, -1);
            assert!(
                popover.width() <= natural,
                "{}: the popover was laid out {} wide (natural {natural}) on a {} wide window",
                window.type_().name(),
                popover.width(),
                anchor.width()
            );
            popover.popdown();
            popover.unparent();
            window.destroy();
            pump(50);
        }
    }
}
