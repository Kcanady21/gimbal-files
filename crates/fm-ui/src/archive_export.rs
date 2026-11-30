// SPDX-License-Identifier: GPL-3.0-or-later
//! Handing archive entries to another application.
//!
//! Inside Gimbal, rows from an archive travel as [`ArchiveEntries`] (through-
//! paths) and a drop or paste becomes the A3 Extract job. Another application
//! cannot use a through-path, so this provider also offers `text/uri-list`
//! (and, on the clipboard, the GNOME and KDE copy formats). Nothing is
//! extracted when the drag starts: only when the other application asks for
//! one of those file formats does the provider submit a private fileops job
//! that writes the entries under `archive-out/<id>/` and hands over those
//! paths.
//!
//! Gimbal's own drop targets keep asking for the `ArchiveEntries` GType first.
//! A `GtkDropTarget` matches its own GTypes in order
//! (`gtk-4.22.4:gtk/gtkdroptarget.c:326`), and `text/uri-list` is a MIME type,
//! never a GType, so a drop into Gimbal cannot pick the file list.

use std::cell::RefCell;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::{Rc, Weak};

use gtk::gdk::subclass::prelude::*;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use fm_core::archive::ArchiveIndex;
use fm_core::workspace::WindowId;

use crate::app::Process;
use crate::fileops::clipboard::{self, ARCHIVE_ENTRIES, ClipboardMode, GNOME, KDE, URI_LIST};

/// The most unpacked bytes one drag or copy may hand to another application.
/// A larger selection keeps the private type only, exactly as A3 behaved.
pub const EXPORT_CAP_BYTES: u64 = 1 << 30;

/// What the status line says when the cap keeps a selection inside Gimbal.
pub const TOO_LARGE: &str = "Too large to hand to another app; use Extract To… first.";

/// What an export says if a locked archive is somehow asked for files.
pub const LOCKED: &str = "Unlock the archive and drag again.";

/// Gimbal's private value for rows inside an archive. It carries through-path
/// URIs, so a Gimbal drop or paste can turn them into an Extract job.
#[derive(Clone, Debug, PartialEq, Eq, glib::Boxed)]
#[boxed_type(name = "GimbalArchiveEntries")]
pub struct ArchiveEntries(Vec<String>);

impl ArchiveEntries {
    pub fn new(paths: &[PathBuf]) -> Self {
        Self(
            paths
                .iter()
                .map(|path| gio::File::for_path(path).uri().to_string())
                .collect(),
        )
    }

    pub fn paths(&self) -> Vec<PathBuf> {
        self.0
            .iter()
            .filter_map(|uri| gio::File::for_uri(uri).path())
            .collect()
    }
}

/// The MIME types the provider offers for another application. The
/// `ArchiveEntries` GType is added by [`content_formats`] and is not a MIME
/// type.
pub fn offered_mimes(over_cap: bool, clipboard: bool) -> Vec<&'static str> {
    let mut mimes = vec![ARCHIVE_ENTRIES];
    if !over_cap {
        mimes.push(URI_LIST);
        if clipboard {
            mimes.push(GNOME);
            mimes.push(KDE);
        }
    }
    mimes
}

/// The provider's whole format list, in the order it advertises them.
pub fn content_formats(over_cap: bool, clipboard: bool) -> gdk::ContentFormats {
    let builder = gdk::ContentFormatsBuilder::new().add_type(ArchiveEntries::static_type());
    let builder = offered_mimes(over_cap, clipboard)
        .into_iter()
        .fold(builder, |builder, mime| builder.add_mime_type(mime));
    builder.build()
}

/// The unpacked size of the selected entries from the archive's index. A
/// folder counts everything below it; an entry the index does not know adds
/// nothing. Saturating arithmetic keeps a hostile index from wrapping.
pub fn unpacked_bytes(index: &ArchiveIndex, entries: &[PathBuf]) -> u64 {
    entries.iter().fold(0u64, |total, entry| {
        total.saturating_add(entry_bytes(index, entry))
    })
}

fn entry_bytes(index: &ArchiveIndex, entry: &Path) -> u64 {
    match index.entry(entry) {
        Some(found) if found.is_folder() => fm_core::archive::folder_totals(index, entry).bytes,
        Some(found) => found.size,
        None => 0,
    }
}

/// `text/uri-list`: one URI per line, CRLF-terminated as RFC 2483 asks.
pub fn uri_list_text(paths: &[PathBuf]) -> String {
    let mut text = String::new();
    for path in paths {
        text.push_str(&gio::File::for_path(path).uri());
        text.push_str("\r\n");
    }
    text
}

/// The text for one file format. `None` means the provider does not offer it.
pub fn format_text(mime: &str, paths: &[PathBuf]) -> Option<String> {
    match mime {
        URI_LIST => Some(uri_list_text(paths)),
        GNOME => {
            let uris: Vec<String> = paths
                .iter()
                .map(|path| gio::File::for_path(path).uri().to_string())
                .collect();
            Some(clipboard::gnome_copied_files(ClipboardMode::Copy, &uris))
        }
        KDE => Some(clipboard::kde_cut_selection(ClipboardMode::Copy).to_string()),
        _ => None,
    }
}

fn is_export_mime(mime: &str) -> bool {
    matches!(mime, URI_LIST | GNOME | KDE)
}

/// What one provider was built for. Paths are through-paths; `entries` are the
/// same selection as archive-inner paths.
#[derive(Clone)]
struct Spec {
    paths: Vec<PathBuf>,
    archive: PathBuf,
    entries: Vec<OsString>,
    over_cap: bool,
    /// The selection touches an encrypted entry the window has not unlocked.
    /// The provider keeps the private type only and the caller asks first.
    locked: bool,
    /// False when the archive's index was not available, so the cap could not
    /// be measured. The provider then keeps the private type only, but the
    /// "too large" sentence would be misleading and is not shown.
    size_known: bool,
    clipboard: bool,
    process: Weak<Process>,
    window: WindowId,
}

struct Waiter {
    mime: String,
    stream: gio::OutputStream,
    sender: gio::GioFutureResult<Result<(), glib::Error>>,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Working(Vec<Waiter>),
    Done(Result<crate::fileops::ExportFiles, String>),
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ArchiveExport {
        pub(super) spec: RefCell<Option<Spec>>,
        pub(super) state: RefCell<State>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ArchiveExport {
        const NAME: &'static str = "GimbalArchiveExport";
        type Type = super::ArchiveExport;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for ArchiveExport {}

    impl ContentProviderImpl for ArchiveExport {
        fn formats(&self) -> gdk::ContentFormats {
            match self.spec.borrow().as_ref() {
                Some(spec) => content_formats(spec.over_cap || spec.locked, spec.clipboard),
                None => gdk::ContentFormats::new(&[]),
            }
        }

        fn value(&self, type_: glib::Type) -> Result<glib::Value, glib::Error> {
            if type_.is_a(ArchiveEntries::static_type()) {
                let spec = self.spec.borrow();
                let spec = spec.as_ref().ok_or_else(|| {
                    glib::Error::new(gio::IOErrorEnum::Failed, "the export has no paths")
                })?;
                return Ok(ArchiveEntries::new(&spec.paths).to_value());
            }
            Err(glib::Error::new(
                gio::IOErrorEnum::NotSupported,
                "Gimbal's archive export does not provide that value.",
            ))
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            _io_priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let mime = mime_type.to_string();
            let stream = stream.clone();
            let object = self.ref_counted();
            Box::pin(gio::GioFuture::new(
                &object,
                move |object, _cancellable, sender| {
                    let imp = &**object;
                    if mime == ARCHIVE_ENTRIES {
                        let text = imp
                            .spec
                            .borrow()
                            .as_ref()
                            .map(|spec| clipboard::archive_entries_text(&spec.paths))
                            .unwrap_or_default();
                        write_then_resolve(&stream, text, sender);
                        return;
                    }
                    if !is_export_mime(&mime) {
                        sender.resolve(Err(glib::Error::new(
                            gio::IOErrorEnum::NotSupported,
                            "Gimbal's archive export does not provide that format.",
                        )));
                        return;
                    }
                    let (over_cap, locked) = {
                        let spec = imp.spec.borrow();
                        spec.as_ref()
                            .map(|spec| (spec.over_cap, spec.locked))
                            .unwrap_or((true, false))
                    };
                    if locked {
                        sender.resolve(Err(glib::Error::new(
                            gio::IOErrorEnum::NotSupported,
                            LOCKED,
                        )));
                        return;
                    }
                    if over_cap {
                        sender.resolve(Err(glib::Error::new(
                            gio::IOErrorEnum::NotSupported,
                            TOO_LARGE,
                        )));
                        return;
                    }
                    let waiter = Waiter {
                        mime,
                        stream,
                        sender,
                    };
                    let start = {
                        let mut state = imp.state.borrow_mut();
                        match &mut *state {
                            State::Done(result) => {
                                let result = result.clone();
                                drop(state);
                                deliver(imp, result, vec![waiter]);
                                false
                            }
                            State::Working(waiters) => {
                                waiters.push(waiter);
                                false
                            }
                            State::Idle => {
                                *state = State::Working(vec![waiter]);
                                true
                            }
                        }
                    };
                    if start {
                        start_export(object, imp);
                    }
                },
            ))
        }
    }
}

glib::wrapper! {
    /// A `GdkContentProvider` for one selection of archive rows. It offers the
    /// private value and type always, and ordinary file formats under the cap.
    pub struct ArchiveExport(ObjectSubclass<imp::ArchiveExport>) @extends gdk::ContentProvider;
}

impl ArchiveExport {
    /// Build the provider for one selection. Every path must be under
    /// `archive`; an empty selection, or one from another archive, gets `None`.
    ///
    /// The cap is measured from the index the archive view already holds. No
    /// archive is read here and nothing is extracted.
    pub fn new(
        archive: PathBuf,
        index: Option<&ArchiveIndex>,
        paths: &[PathBuf],
        clipboard: bool,
        process: Weak<Process>,
        window: WindowId,
    ) -> Option<Self> {
        if paths.is_empty() {
            return None;
        }
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            let inner = path.strip_prefix(&archive).ok()?;
            if inner.as_os_str().is_empty() {
                return None;
            }
            entries.push(inner.as_os_str().to_os_string());
        }
        let (over_cap, size_known) = match index {
            Some(index) => {
                let inner: Vec<PathBuf> = entries
                    .iter()
                    .map(|entry| PathBuf::from(entry.as_os_str()))
                    .collect();
                (unpacked_bytes(index, &inner) > EXPORT_CAP_BYTES, true)
            }
            None => (true, false),
        };
        let locked = match (process.upgrade(), index) {
            (Some(process), Some(index)) => {
                process.archive_selection_locked(&archive, index, &entries)
            }
            (Some(process), None) => !process.archive_unlocked(&archive),
            _ => true,
        };
        if locked && let Some(process) = process.upgrade() {
            // The other app asks for the bytes after the drop, with no window
            // to prompt in. Ask now; the current drag keeps the private type.
            let archive_done = archive.clone();
            let process_done = process.clone();
            process.prompt_archive_password(
                window,
                &archive,
                false,
                Rc::new(move |password| {
                    if let Some(password) = password {
                        process_done.remember_archive_password(&archive_done, password);
                    }
                }),
            );
        }
        let export: Self = glib::Object::builder().build();
        *export.imp().spec.borrow_mut() = Some(Spec {
            paths: paths.to_vec(),
            archive,
            entries,
            over_cap,
            locked,
            size_known,
            clipboard,
            process,
            window,
        });
        Some(export)
    }

    /// Whether the cap kept this selection inside Gimbal. Formats then offer
    /// the private type only.
    pub fn over_cap(&self) -> bool {
        self.imp()
            .spec
            .borrow()
            .as_ref()
            .is_some_and(|spec| spec.over_cap)
    }

    /// Whether the status line should explain the cap. It stays quiet when
    /// the index was missing, because the size was never measured.
    pub fn shows_too_large(&self) -> bool {
        self.imp()
            .spec
            .borrow()
            .as_ref()
            .is_some_and(|spec| spec.size_known && spec.over_cap && !spec.locked)
    }

    /// The window the status line belongs to.
    pub fn window(&self) -> Option<WindowId> {
        self.imp().spec.borrow().as_ref().map(|spec| spec.window)
    }
}

/// Write `text` to the other app's stream without blocking the GTK thread,
/// then resolve its future. The stream is a pipe to another process: a large
/// URI list and a slow reader would stall a synchronous write, and the window
/// with it. (P2bh review: GTK's own providers write asynchronously too.)
fn write_then_resolve(
    stream: &gio::OutputStream,
    text: String,
    sender: gio::GioFutureResult<Result<(), glib::Error>>,
) {
    let write = stream.write_all_future(text.into_bytes(), glib::Priority::DEFAULT);
    glib::MainContext::default().spawn_local(async move {
        let outcome = match write.await {
            Ok((_, _, None)) => Ok(()),
            Ok((_, _, Some(error))) | Err((_, error)) => Err(error),
        };
        sender.resolve(outcome);
    });
}

/// Write the copies' URIs in the format each waiter asked for, then resolve
/// its future. A failed write resolves that waiter with the error.
fn deliver(
    imp: &imp::ArchiveExport,
    result: Result<crate::fileops::ExportFiles, String>,
    waiters: Vec<Waiter>,
) {
    for waiter in waiters {
        let outcome = match &result {
            Ok(files) => match format_text(&waiter.mime, &files.files) {
                Some(text) => {
                    write_then_resolve(&waiter.stream, text, waiter.sender);
                    continue;
                }
                None => Err(glib::Error::new(
                    gio::IOErrorEnum::NotSupported,
                    "Gimbal's archive export does not provide that format.",
                )),
            },
            Err(reason) => {
                show_status(imp, reason);
                Err(glib::Error::new(gio::IOErrorEnum::Failed, reason.as_str()))
            }
        };
        waiter.sender.resolve(outcome);
    }
}

/// Submit the private export request once per provider. The waiters stay in
/// `Working` until the worker's report arrives.
fn start_export(
    object: &glib::subclass::ObjectImplRef<imp::ArchiveExport>,
    imp: &imp::ArchiveExport,
) {
    let spec = imp.spec.borrow().clone();
    let Some(spec) = spec else {
        fail_waiters(imp, "Gimbal's archive export has no entries.".to_string());
        return;
    };
    let Some(process) = spec.process.upgrade() else {
        fail_waiters(imp, "The window is gone.".to_string());
        return;
    };
    let Some(fileops) = process.fileops() else {
        fail_waiters(imp, "Gimbal's file operations are not ready.".to_string());
        return;
    };
    if !fileops.can_accept() {
        fail_waiters(
            imp,
            "Too many file operations are already waiting.".to_string(),
        );
        return;
    }
    let object = glib::subclass::ObjectImplRef::<imp::ArchiveExport>::clone(object);
    let done: crate::fileops::ExportDone = Box::new(move |result| {
        let imp = &*object;
        let waiters = take_waiters(imp);
        *imp.state.borrow_mut() = State::Done(result.clone());
        deliver(imp, result, waiters);
    });
    fileops.submit_export(
        spec.window,
        spec.archive.clone(),
        spec.entries.clone(),
        done,
    );
}

fn take_waiters(imp: &imp::ArchiveExport) -> Vec<Waiter> {
    let mut state = imp.state.borrow_mut();
    if matches!(&*state, State::Working(_)) {
        match std::mem::replace(&mut *state, State::Idle) {
            State::Working(waiters) => waiters,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

fn fail_waiters(imp: &imp::ArchiveExport, reason: String) {
    let waiters = take_waiters(imp);
    *imp.state.borrow_mut() = State::Done(Err(reason.clone()));
    show_status(imp, &reason);
    deliver(imp, Err(reason), waiters);
}

fn show_status(imp: &imp::ArchiveExport, message: &str) {
    let (process, window) = {
        let spec = imp.spec.borrow();
        let Some(spec) = spec.as_ref() else {
            return;
        };
        (spec.process.clone(), spec.window)
    };
    if let Some(process) = process.upgrade()
        && let Some(ui) = process.window(window)
    {
        ui.show_summary(message, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::archive::{ArchiveKind, CreateOptions, ReadOptions};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "gimbal-p2bh-{name}-{}-{:?}-{nanos}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch folder");
        path
    }

    fn build_zip(root: &Path, name: &str, files: &[(&str, &[u8])]) -> (PathBuf, ArchiveIndex) {
        let source = root.join("source");
        std::fs::create_dir_all(&source).expect("source");
        let mut sources = Vec::new();
        for (path, bytes) in files {
            let file = source.join(path);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).expect("parent");
            }
            std::fs::write(&file, bytes).expect("file");
            sources.push(file);
        }
        let archive = root.join(name);
        fm_core::archive::create(
            ArchiveKind::Zip,
            &sources,
            &source,
            &archive,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .expect("archive");
        let index =
            fm_core::archive::list(&archive, &ReadOptions::default(), &|| false).expect("index");
        (archive, index)
    }

    fn entries(raw: &[&str]) -> Vec<PathBuf> {
        raw.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn the_format_list_depends_on_the_cap_and_the_clipboard() {
        assert_eq!(offered_mimes(false, false), [ARCHIVE_ENTRIES, URI_LIST]);
        assert_eq!(
            offered_mimes(false, true),
            [ARCHIVE_ENTRIES, URI_LIST, GNOME, KDE]
        );
        assert_eq!(offered_mimes(true, false), [ARCHIVE_ENTRIES]);
        assert_eq!(offered_mimes(true, true), [ARCHIVE_ENTRIES]);
    }

    #[test]
    fn the_cap_arithmetic_counts_folders_from_the_index() {
        let scratch = scratch("cap");
        let (_, index) = build_zip(
            &scratch,
            "a.zip",
            &[("one.txt", b"12345"), ("docs/two.txt", b"1234567890")],
        );
        assert_eq!(unpacked_bytes(&index, &entries(&["one.txt"])), 5);
        assert_eq!(unpacked_bytes(&index, &entries(&["docs"])), 10);
        assert_eq!(unpacked_bytes(&index, &entries(&["one.txt", "docs"])), 15);
        assert_eq!(unpacked_bytes(&index, &entries(&["missing"])), 0);
        assert!(unpacked_bytes(&index, &entries(&["one.txt", "docs"])) <= EXPORT_CAP_BYTES);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn each_file_format_has_its_own_text() {
        let paths = entries(&["/tmp/gimbal-cache/archive-out/1-2-0/a.txt"]);
        let uri = "file:///tmp/gimbal-cache/archive-out/1-2-0/a.txt";
        assert_eq!(uri_list_text(&paths), format!("{uri}\r\n"));
        assert_eq!(format_text(GNOME, &paths).unwrap(), format!("copy\n{uri}"));
        assert_eq!(format_text(KDE, &paths).unwrap(), "0");
        assert_eq!(clipboard::archive_entries_text(&paths), format!("{uri}"));
        assert!(format_text("text/plain", &paths).is_none());
    }

    struct QuietClipboard;

    impl crate::fileops::clipboard::Reader for QuietClipboard {
        fn read(
            &self,
            _display: Option<&gdk::Display>,
            done: Box<dyn FnOnce(Result<clipboard::ClipboardPayload, String>)>,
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

    /// Run one provider write to completion, polling the manual fileops worker
    /// while the future waits for its report.
    fn write(
        provider: &gdk::ContentProvider,
        mime: &str,
        fileops: &Rc<crate::fileops::FileOps>,
    ) -> Result<Vec<u8>, String> {
        let stream = gio::MemoryOutputStream::new_resizable();
        let result: Rc<RefCell<Option<Result<(), String>>>> = Rc::new(RefCell::new(None));
        let provider = provider.clone();
        let out = stream.clone();
        let slot = result.clone();
        let mime = mime.to_string();
        let _handle = glib::spawn_future_local(async move {
            let outcome = provider
                .write_mime_type_future(&mime, &out, glib::Priority::DEFAULT)
                .await;
            *slot.borrow_mut() = Some(outcome.map_err(|error| error.message().to_string()));
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while result.borrow().is_none() && Instant::now() < deadline {
            fileops.poll_for_tests();
            pump(10);
        }
        match result.borrow_mut().take() {
            Some(Ok(())) => {
                let _ = stream.close(gio::Cancellable::NONE);
                Ok(stream.steal_as_bytes().as_ref().to_vec())
            }
            Some(Err(reason)) => Err(reason),
            None => Err("the write did not finish".to_string()),
        }
    }

    fn cache_folders() -> Vec<PathBuf> {
        let root = fm_core::fileops::archive_export_cache_root();
        std::fs::read_dir(&root)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn content_of(provider: &ArchiveExport) -> &gdk::ContentProvider {
        provider.upcast_ref()
    }

    fn export_mimes(provider: &gdk::ContentProvider) -> Vec<String> {
        provider
            .formats()
            .mime_types()
            .iter()
            .map(|mime| mime.to_string())
            .collect()
    }

    /// Run one ignored inner test in its own process with scratch XDG dirs,
    /// including the cache the export writes into.
    fn run_inner(name: &str) {
        let scratch = scratch("export-child");
        let config = scratch.join("config");
        let state = scratch.join("state");
        let data = scratch.join("data");
        let cache = scratch.join("cache");
        for dir in [&config, &state, &data, &cache] {
            std::fs::create_dir_all(dir).expect("scratch XDG");
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", name, "--ignored", "--nocapture"])
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("the real archive-export regression");
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            output.status.success(),
            "{name} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the inner regression did not run"
        );
    }

    #[test]
    fn a_locked_export_offers_only_the_private_type() {
        run_inner("archive_export::tests::a_locked_export_offers_only_the_private_type_inner");
    }

    #[test]
    fn a_cancelled_export_leaves_no_folder() {
        run_inner("archive_export::tests::a_cancelled_export_leaves_no_folder_inner");
    }

    /// P2at's shape: a real GTK process with its own scratch XDG dirs,
    /// including the cache the export writes into.
    #[test]
    fn real_archive_export_hands_copies_to_another_app() {
        let scratch = scratch("export-outer");
        let config = scratch.join("config");
        let state = scratch.join("state");
        let data = scratch.join("data");
        let cache = scratch.join("cache");
        for dir in [&config, &state, &data, &cache] {
            std::fs::create_dir_all(dir).expect("scratch XDG");
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "archive_export::tests::real_archive_export_hands_copies_to_another_app_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("the real archive-export regression");
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            output.status.success(),
            "the real archive-export regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the inner archive-export regression did not run"
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess archive-export regression"]
    fn real_archive_export_hands_copies_to_another_app_inner() {
        use std::os::unix::fs::PermissionsExt;

        gtk::init().expect("the archive-export regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let scratch = scratch("export-inner");
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let (archive, index) = build_zip(
            &scratch,
            "sample.zip",
            &[("README.txt", b"read me"), ("docs/report.txt", b"report")],
        );

        let process = Process::headless(scratch.join("config.toml"), home, Rc::new(QuietClipboard));
        let window = process.seed_window(archive.clone());
        let fileops = process.fileops().expect("fileops");

        // The private value, and the private MIME write, extract nothing.
        let provider = ArchiveExport::new(
            archive.clone(),
            Some(&index),
            &[archive.join("README.txt")],
            false,
            Rc::downgrade(&process),
            window,
        )
        .expect("provider");
        assert_eq!(
            export_mimes(content_of(&provider)),
            [ARCHIVE_ENTRIES, URI_LIST]
        );
        let value = provider
            .value(ArchiveEntries::static_type())
            .expect("private value");
        assert_eq!(
            value.get::<ArchiveEntries>().expect("entries").paths(),
            [archive.join("README.txt")]
        );
        let private =
            write(content_of(&provider), ARCHIVE_ENTRIES, &fileops).expect("private write");
        assert!(String::from_utf8_lossy(&private).contains("sample.zip/README.txt"));
        assert!(cache_folders().is_empty(), "the private type extracted");

        // A Gimbal drop target picks the private GType, never the URI list.
        let target = crate::dnd::make_target();
        assert_eq!(
            target
                .formats()
                .expect("the drop target's formats")
                .match_type(&content_of(&provider).formats()),
            ArchiveEntries::static_type()
        );

        // text/uri-list asks for the copies.
        let first = write(content_of(&provider), URI_LIST, &fileops).expect("uri-list write");
        let first_text = String::from_utf8_lossy(&first).into_owned();
        let first_folder = cache_folders();
        assert_eq!(first_folder.len(), 1, "{first_text}");
        assert!(
            first_text.starts_with(&format!("file://{}/", first_folder[0].display())),
            "{first_text}"
        );
        assert!(first_text.ends_with("\r\n"), "{first_text:?}");
        let copy = first_folder[0].join("README.txt");
        assert_eq!(std::fs::read(&copy).expect("copy"), b"read me");
        assert_eq!(
            std::fs::metadata(&copy).expect("mode").permissions().mode() & 0o777,
            0o644,
            "the copy keeps the archive's mode, not 0444"
        );

        // A second request reuses the same folder.
        let second =
            write(content_of(&provider), URI_LIST, &fileops).expect("second uri-list write");
        assert_eq!(String::from_utf8_lossy(&second), first_text);
        assert_eq!(cache_folders(), first_folder);
        assert_ne!(
            std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o444,
            "the copy is not A3's read-only open copy"
        );

        // GNOME's clipboard format is built from the same copies.
        let gnome = write(content_of(&provider), GNOME, &fileops).expect("GNOME write");
        let gnome = String::from_utf8_lossy(&gnome).into_owned();
        assert!(gnome.starts_with("copy\nfile://"), "{gnome}");
        assert_eq!(cache_folders(), first_folder);

        // A folder selection extracts the folder with its own name.
        let folder_provider = ArchiveExport::new(
            archive.clone(),
            Some(&index),
            &[archive.join("docs")],
            false,
            Rc::downgrade(&process),
            window,
        )
        .expect("folder provider");
        let folder_list =
            write(content_of(&folder_provider), URI_LIST, &fileops).expect("folder write");
        let target = String::from_utf8_lossy(&folder_list).into_owned();
        assert!(target.ends_with("/docs\r\n"), "{target}");
        let docs = target
            .trim_end()
            .strip_prefix("file://")
            .map(PathBuf::from)
            .expect("a path");
        assert_eq!(
            std::fs::read(docs.join("report.txt")).expect("nested"),
            b"report"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_refused_entry_is_left_out_of_the_export_list() {
        use fm_core::fileops::{Action, ItemOutcome, ItemResult, Report};
        let report = Report {
            cancelled: false,
            items: vec![
                ItemResult {
                    action: Action::Export,
                    source: PathBuf::from("/tmp/a.zip/good.txt"),
                    target: Some(PathBuf::from("/cache/archive-out/1-2-0/good.txt")),
                    trash: None,
                    outcome: ItemOutcome::Done,
                },
                ItemResult {
                    action: Action::Export,
                    source: PathBuf::from("/tmp/a.zip/secret.txt"),
                    target: None,
                    trash: None,
                    outcome: ItemOutcome::Refused("secret.txt is password-protected.".to_string()),
                },
            ],
            ..Report::default()
        };
        let files = crate::fileops::export_outcome(&report).expect("one good copy");
        assert_eq!(
            files.files,
            [PathBuf::from("/cache/archive-out/1-2-0/good.txt")]
        );
        assert_eq!(files.folder, PathBuf::from("/cache/archive-out/1-2-0"));
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess archive-export regression"]
    fn a_locked_export_offers_only_the_private_type_inner() {
        gtk::init().expect("the archive-export regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let scratch = scratch("export-encrypted");
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let encrypted = scratch.join("enc.zip");
        std::fs::write(
            &encrypted,
            include_bytes!("../../fm-core/src/archive/fixtures/enc.zip"),
        )
        .expect("encrypted fixture");

        let process = Process::headless(scratch.join("config.toml"), home, Rc::new(QuietClipboard));
        let window = process.seed_window(encrypted.clone());
        let fileops = process.fileops().expect("fileops");

        let index = fm_core::archive::list(&encrypted, &ReadOptions::default(), &|| false)
            .expect("encrypted index");
        let entry = index
            .children("")
            .first()
            .expect("the fixture's entry")
            .path
            .clone();
        let refused = ArchiveExport::new(
            encrypted.clone(),
            Some(&index),
            &[encrypted.join(&entry)],
            false,
            Rc::downgrade(&process),
            window,
        )
        .expect("refused provider");
        let reason = write(content_of(&refused), URI_LIST, &fileops).expect_err("locked");
        assert_eq!(reason, LOCKED);
        assert!(cache_folders().is_empty(), "a locked export left a folder");

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess archive-export regression"]
    fn a_cancelled_export_leaves_no_folder_inner() {
        use std::sync::{Arc, Condvar, Mutex};

        gtk::init().expect("the archive-export regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let scratch = scratch("export-cancel");
        let home = scratch.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let (archive, index) = build_zip(&scratch, "sample.zip", &[("a.txt", b"a")]);
        let process = Process::headless(scratch.join("config.toml"), home, Rc::new(QuietClipboard));
        let window = process.seed_window(archive.clone());

        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_hook = entered.clone();
        let release_hook = release.clone();
        let hook: crate::fileops::WorkerPause = Arc::new(move |boundary, _id| {
            if boundary != "planned" {
                return;
            }
            *entered_hook.0.lock().expect("entered") = true;
            entered_hook.1.notify_all();
            let mut open = release_hook.0.lock().expect("release");
            while !*open {
                open = release_hook.1.wait(open).expect("release");
            }
        });
        process.install_fileops_with_pause(hook);
        let fileops = process.fileops().expect("fileops");

        let provider = ArchiveExport::new(
            archive.clone(),
            Some(&index),
            &[archive.join("a.txt")],
            false,
            Rc::downgrade(&process),
            window,
        )
        .expect("provider");
        let stream = gio::MemoryOutputStream::new_resizable();
        let outcome: Rc<RefCell<Option<Result<(), String>>>> = Rc::new(RefCell::new(None));
        let out = stream.clone();
        let slot = outcome.clone();
        let export = provider.clone();
        let _handle = glib::spawn_future_local(async move {
            let result = export
                .write_mime_type_future(URI_LIST, &out, glib::Priority::DEFAULT)
                .await;
            *slot.borrow_mut() = Some(result.map_err(|error| error.message().to_string()));
        });

        {
            let (lock, _wake) = &*entered;
            let mut seen = lock.lock().expect("entered");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !*seen && Instant::now() < deadline {
                drop(seen);
                fileops.poll_for_tests();
                pump(10);
                seen = lock.lock().expect("entered");
            }
            assert!(*seen, "the worker never reached the plan boundary");
        }
        fileops.cancel_current();
        *release.0.lock().expect("release") = true;
        release.1.notify_all();

        let deadline = Instant::now() + Duration::from_secs(10);
        while outcome.borrow().is_none() && Instant::now() < deadline {
            fileops.poll_for_tests();
            pump(10);
        }
        let result = outcome.borrow_mut().take().expect("finished");
        assert!(result.is_err(), "a cancelled export wrote a file list");
        assert!(
            cache_folders().is_empty(),
            "a cancelled export left a folder"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn the_sweep_uses_the_shared_cache_name() {
        // The pure sweep's own test lives in fm-core; this only keeps the two
        // roots' names together for the UI's startup log.
        assert!(fm_core::fileops::archive_export_cache_root().ends_with("archive-out"));
    }
}
