// SPDX-License-Identifier: GPL-3.0-or-later
//! The archive side of the folder view: one row source, its cache, the
//! synthetic `gio::FileInfo`s and the read-only command route.
//!
//! The archive table of contents is A1's [`ArchiveIndex`](fm_core::archive::ArchiveIndex).
//! The grid never sees the archive as a GIO folder: this module turns one
//! folder's [`Entry`](fm_core::archive::Entry)s into the `gio::FileInfo`s the
//! existing filter, sorter and presenters already understand.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gtk::gio;
use gtk::glib;

use fm_core::archive::{ArchiveIndex, Entry, EntryKind};

/// The most archive indexes one process keeps. Four covers the archive a user
/// is browsing, its neighbour, and the two most recent detours; moving within
/// one archive never re-lists.
pub const CACHE_LIMIT: usize = 4;

/// The message every write command inside an archive gets.
pub const READ_ONLY: &str = "Archives are read-only in Gimbal.";
/// Copy, drag out and opening a file inside belong to A3.
pub const EXTRACT_LATER: &str = "Extracting from archives comes in a later update.";
/// The full Properties window reads real paths; A2 refuses it.
pub const PROPERTIES_LATER: &str = "Properties of archive entries comes in a later update.";
/// Search over an index is not wired yet.
pub const SEARCH_LATER: &str = "Search inside archives comes in a later update.";

/// One cached index's identity: the archive file, its size and its mtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheKey {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl CacheKey {
    pub fn for_path(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// The process-wide parsed indexes, most recently used first.
#[derive(Default)]
pub struct Cache {
    entries: RefCell<Vec<(CacheKey, Arc<ArchiveIndex>)>>,
}

impl Cache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &CacheKey) -> Option<Arc<ArchiveIndex>> {
        let entries = self.entries.borrow();
        let index = entries.iter().position(|(cached, _)| cached == key)?;
        let value = entries[index].1.clone();
        drop(entries);
        // A hit becomes the most recent one.
        let mut entries = self.entries.borrow_mut();
        if let Some(position) = entries.iter().position(|(cached, _)| cached == key) {
            let entry = entries.remove(position);
            entries.insert(0, entry);
        }
        Some(value)
    }

    /// Any index for `path`, regardless of the file's current size or mtime.
    /// The preview uses this read-only lookup for a selected row.
    pub fn latest(&self, path: &Path) -> Option<Arc<ArchiveIndex>> {
        self.entries
            .borrow()
            .iter()
            .find(|(key, _)| key.path == path)
            .map(|(_, index)| index.clone())
    }

    pub fn insert(&self, key: CacheKey, index: Arc<ArchiveIndex>) {
        let mut entries = self.entries.borrow_mut();
        entries.retain(|(cached, _)| cached.path != key.path && cached != &key);
        entries.insert(0, (key, index));
        entries.truncate(CACHE_LIMIT);
    }

    pub fn remove_path(&self, path: &Path) {
        self.entries
            .borrow_mut()
            .retain(|(key, _)| key.path != path);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.borrow().len()
    }
}

/// The sentence A2 shows beside an entry whose stored path is unsafe, whose
/// bytes are encrypted, or whose compression method A1 cannot read.
pub fn warning(entry: &Entry) -> Option<String> {
    if entry.unsafe_path {
        return Some("This stored name would write outside the archive.".to_string());
    }
    if entry.encrypted {
        return Some("This entry is password-protected.".to_string());
    }
    if let Some(method) = &entry.unsupported {
        return Some(format!(
            "This entry uses a compression method Gimbal can't read ({method})."
        ));
    }
    None
}

/// The `standard::content-type` a row reports. Folders and links use GIO's
/// own names so the Type column, dimming and default-app icon agree with a
/// real folder listing.
fn content_type_for(entry: &Entry) -> String {
    match entry.kind {
        EntryKind::Folder => "inode/directory".to_string(),
        EntryKind::Symlink => "inode/symlink".to_string(),
        EntryKind::File | EntryKind::Other => {
            gio::content_type_guess(Some(Path::new(entry.name())), None)
                .0
                .to_string()
        }
    }
}

fn file_type_for(entry: &Entry) -> gio::FileType {
    match entry.kind {
        EntryKind::Folder => gio::FileType::Directory,
        EntryKind::Symlink => gio::FileType::SymbolicLink,
        EntryKind::File | EntryKind::Other => gio::FileType::Regular,
    }
}

/// Builds the synthetic `gio::FileInfo` one archive entry row needs.
///
/// The grid, list, hidden filter and sorter read only `standard::*` and
/// `time::modified`; the two `gimbal::archive-*` attributes are the way back
/// to A1's `Entry` and to the sentence a warning row shows. A missing
/// `time::created` is deliberate: the Created column correctly shows "—".
pub fn info_for_entry(entry: &Entry) -> gio::FileInfo {
    let info = gio::FileInfo::new();
    info.set_name(Path::new(entry.name()));
    info.set_display_name(&entry.name().to_string_lossy());
    info.set_file_type(file_type_for(entry));
    info.set_size(if entry.is_folder() {
        0
    } else {
        i64::try_from(entry.size).unwrap_or(i64::MAX)
    });
    let content_type = content_type_for(entry);
    info.set_content_type(&content_type);
    info.set_icon(&gio::content_type_get_icon(&content_type));
    info.set_is_symlink(entry.kind == EntryKind::Symlink);
    if let Some(target) = &entry.link_target {
        info.set_symlink_target(Path::new(target));
    }
    if let Some(modified) = entry.modified
        && let Ok(since) = modified.duration_since(UNIX_EPOCH)
    {
        let seconds = i64::try_from(since.as_secs()).unwrap_or(i64::MAX);
        if let Ok(date) = glib::DateTime::from_unix_utc(seconds) {
            info.set_modification_date_time(&date);
        }
        info.set_attribute_uint64("time::modified", seconds as u64);
        info.set_attribute_uint32("time::modified-usec", since.subsec_micros());
    }
    if let Some(mode) = entry.unix_mode {
        info.set_attribute_uint32("unix::mode", mode);
    }
    // The grid's folder-size and thumbnail identities read these even though
    // archive rows never start either worker. A real value answers without a
    // GIO critical; zero says "not a filesystem inode".
    info.set_attribute_uint32("unix::device", 0);
    info.set_attribute_uint64("unix::inode", 0);
    // A3 will need the exact inner path from the row. The lossy string keeps
    // the common case readable; the archive cache's index remains the
    // authority for non-UTF-8 bytes.
    info.set_attribute_string("gimbal::archive-entry", &entry.path.to_string_lossy());
    if let Some(warning) = warning(entry) {
        info.set_attribute_string("gimbal::archive-warning", &warning);
    }
    info
}

pub fn has_warning(info: &gio::FileInfo) -> bool {
    info.has_attribute("gimbal::archive-warning")
}

/// What the archive route says about one command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// The ordinary handler decides.
    Allow,
    /// Refuse with this one short sentence.
    Refuse(&'static str),
}

/// The pure read-only route for a tab inside an archive. It follows Trash's
/// [`PageRoute`](crate::trash::PageRoute): one function, tested for every
/// command in the catalogue.
pub fn route(command: &str) -> Route {
    match command {
        // Never edit in place.
        "file.trash" | "file.rename" | "file.new-folder" | "file.new-file" | "file.cut"
        | "file.move" | "file.compress" | "file.paste" => Route::Refuse(READ_ONLY),
        // Getting things out is A3.
        "file.copy" | "file.copy-to-clipboard" => Route::Refuse(EXTRACT_LATER),
        // A1's index can answer a name match, but the search page is built
        // around the filesystem walker; A2 disables it instead of starting a
        // second search shape.
        "search.open" => Route::Refuse(SEARCH_LATER),
        // These read or write real paths; none can work on a row inside an
        // archive yet.
        "file.open-with" | "file.set-default-app" | "file.open-as-admin" => {
            Route::Refuse(EXTRACT_LATER)
        }
        "file.properties" => Route::Refuse(PROPERTIES_LATER),
        _ => Route::Allow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::archive::{ArchiveKind, ArchiveLimits, CreateOptions, create};
    use fm_core::command::COMMANDS;
    use std::ffi::OsString;

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gimbal-p2bd-archive-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch");
        path
    }

    fn sample_entry(folder: bool, name: &str) -> Entry {
        let root = scratch(if folder { "entry-folder" } else { "entry-file" });
        let source = root.join(name);
        if folder {
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("inside.txt"), b"inside").unwrap();
        } else {
            std::fs::write(&source, b"contents").unwrap();
        }
        let dest = root.join("a.zip");
        create(
            ArchiveKind::Zip,
            std::slice::from_ref(&source),
            &root,
            &dest,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let index = fm_core::archive::list(&dest, &ArchiveLimits::default(), &|| false).unwrap();
        let entry = index.entry(Path::new(name)).unwrap().clone();
        let _ = std::fs::remove_dir_all(&root);
        entry
    }

    fn zip_index(root: &Path, name: &str) -> Arc<ArchiveIndex> {
        std::fs::write(root.join(name), b"x").unwrap();
        let dest = root.join("a.zip");
        create(
            ArchiveKind::Zip,
            &[root.join(name)],
            root,
            &dest,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        Arc::new(fm_core::archive::list(&dest, &ArchiveLimits::default(), &|| false).unwrap())
    }

    #[test]
    fn the_cache_is_keyed_by_size_and_mtime_and_keeps_four() {
        let scratch = scratch("cache");
        let archive = scratch.join("a.zip");
        let index = zip_index(&scratch, "a.txt");
        let key = CacheKey::for_path(&archive).expect("a key");
        let cache = Cache::new();
        cache.insert(key.clone(), index.clone());
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&key).is_some());

        // The same path with a different size is a different key.
        std::fs::write(&archive, b"different length").unwrap();
        let changed = CacheKey::for_path(&archive).expect("a key");
        assert_ne!(changed, key);
        assert!(cache.get(&changed).is_none());
        assert!(cache.latest(&archive).is_some());

        for count in 0..5 {
            let path = scratch.join(format!("{count}.zip"));
            std::fs::copy(&archive, &path).unwrap();
            let key = CacheKey::for_path(&path).unwrap();
            cache.insert(key, index.clone());
        }
        assert_eq!(cache.len(), CACHE_LIMIT);
        cache.remove_path(&scratch.join("4.zip"));
        assert_eq!(cache.len(), CACHE_LIMIT - 1);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_file_entry_reports_the_standard_attributes_the_view_reads() {
        let entry = sample_entry(false, "a.txt");
        let info = info_for_entry(&entry);
        assert_eq!(info.name(), OsString::from("a.txt").as_os_str());
        assert_eq!(info.file_type(), gio::FileType::Regular);
        assert_eq!(info.size(), 8);
        assert_eq!(info.content_type().as_deref(), Some("text/plain"));
        assert!(info.has_attribute("time::modified"));
        assert!(info.has_attribute("time::modified-usec"));
        assert!(!info.has_attribute("time::created"));
        assert!(!has_warning(&info));
        assert_eq!(
            info.attribute_string("gimbal::archive-entry").as_deref(),
            Some("a.txt")
        );
    }

    #[test]
    fn a_folder_entry_is_a_directory_with_a_folder_size_and_a_warning_row_keeps_its_sentence() {
        let entry = sample_entry(true, "docs");
        let info = info_for_entry(&entry);
        assert_eq!(info.file_type(), gio::FileType::Directory);
        assert_eq!(info.size(), 0);
        assert_eq!(info.content_type().as_deref(), Some("inode/directory"));

        let mut unsafe_entry = entry.clone();
        unsafe_entry.unsafe_path = true;
        let info = info_for_entry(&unsafe_entry);
        assert!(has_warning(&info));
        assert!(
            info.attribute_string("gimbal::archive-warning")
                .is_some_and(|text| text.contains("outside the archive"))
        );
    }

    #[test]
    fn a_synthesised_folder_and_a_symlink_keep_their_archive_meaning() {
        let root = scratch("entry-synth");
        let deep = root.join("one/two/three.txt");
        std::fs::create_dir_all(deep.parent().unwrap()).unwrap();
        std::fs::write(&deep, b"deep").unwrap();
        std::fs::write(root.join("real.txt"), b"real").unwrap();
        std::os::unix::fs::symlink("real.txt", root.join("link")).unwrap();
        let zip = root.join("a.zip");
        create(
            ArchiveKind::Zip,
            &[deep, root.join("real.txt"), root.join("link")],
            &root,
            &zip,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let index = fm_core::archive::list(&zip, &ArchiveLimits::default(), &|| false).unwrap();

        let synthesised = index.entry(Path::new("one")).expect("a synthesised parent");
        assert!(synthesised.synthesised);
        let info = info_for_entry(synthesised);
        assert_eq!(info.file_type(), gio::FileType::Directory);
        assert_eq!(info.size(), 0);

        let link = index.entry(Path::new("link")).expect("a link");
        assert!(matches!(link.kind, EntryKind::Symlink));
        let info = info_for_entry(link);
        assert_eq!(info.file_type(), gio::FileType::SymbolicLink);
        assert!(info.is_symlink());
        assert_eq!(
            info.symlink_target().as_deref(),
            Some(Path::new("real.txt"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_encrypted_entry_is_a_warning_row_that_is_never_read() {
        let root = scratch("entry-encrypted");
        let encrypted = root.join("enc.zip");
        std::fs::write(
            &encrypted,
            include_bytes!("../../../fm-core/src/archive/fixtures/enc.zip"),
        )
        .unwrap();
        let index =
            fm_core::archive::list(&encrypted, &ArchiveLimits::default(), &|| false).unwrap();
        let entry = index
            .children("")
            .iter()
            .find(|entry| entry.encrypted)
            .expect("the fixture holds an encrypted entry");
        let info = info_for_entry(entry);
        assert!(has_warning(&info));
        assert!(
            info.attribute_string("gimbal::archive-warning")
                .is_some_and(|text| text.contains("password"))
        );
        assert_eq!(
            info.attribute_string("gimbal::archive-entry").as_deref(),
            Some(entry.path.to_string_lossy().as_ref())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_read_only_route_refuses_writes_and_leaves_navigation_alone() {
        for command in [
            "file.trash",
            "file.rename",
            "file.new-folder",
            "file.new-file",
            "file.cut",
            "file.move",
            "file.compress",
            "file.paste",
        ] {
            assert_eq!(route(command), Route::Refuse(READ_ONLY), "{command}");
        }
        for command in ["file.copy", "file.copy-to-clipboard"] {
            assert_eq!(route(command), Route::Refuse(EXTRACT_LATER), "{command}");
        }
        assert_eq!(route("file.properties"), Route::Refuse(PROPERTIES_LATER));
        assert_eq!(route("search.open"), Route::Refuse(SEARCH_LATER));
        for command in [
            "file.open",
            "nav.go",
            "nav.back",
            "nav.up",
            "tab.new",
            "group.split",
            "selection.all",
            "view.toggle-mode",
        ] {
            assert_eq!(route(command), Route::Allow, "{command}");
        }
        // Every command in the catalogue gets an answer.
        for spec in COMMANDS {
            let _ = route(spec.name);
        }
    }
}
