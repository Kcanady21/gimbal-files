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
use fm_core::properties::{self, Permissions, SummaryItem};

/// The most archive indexes one process keeps. Four covers the archive a user
/// is browsing, its neighbour, and the two most recent detours; moving within
/// one archive never re-lists.
pub const CACHE_LIMIT: usize = 4;

/// The message every write command inside an archive gets.
pub const READ_ONLY: &str = "Archives are read-only in Gimbal.";
/// A command that only makes sense for a real file or folder.
pub const NOT_AVAILABLE: &str = "Not available inside an archive.";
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

/// Whether a selection must ask for the archive's password before a job.
/// `unlocked` is the in-memory store's answer for this exact file.
pub fn locked_selection(
    unlocked: bool,
    index: &ArchiveIndex,
    entries: &[std::ffi::OsString],
) -> bool {
    !unlocked && index.touches_encrypted(entries)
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
pub(crate) fn content_type_for(entry: &Entry) -> String {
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

/// The entry an inner path names. [`ArchiveIndex::entry`] deliberately finds
/// only safe names, so an unsafe entry kept at the root is looked up there by
/// its exact stored path.
pub fn entry_at<'a>(index: &'a ArchiveIndex, inner: &Path) -> Option<&'a Entry> {
    index.entry(inner).or_else(|| {
        index
            .children("")
            .iter()
            .find(|entry| entry.unsafe_path && Path::new(&entry.path) == inner)
    })
}

/// The words for one row's Properties window inside an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntryFacts {
    pub name: String,
    pub is_dir: bool,
    pub content_type: String,
    pub type_text: String,
    pub size_text: String,
    pub packed_text: Option<String>,
    pub modified_text: String,
    pub permissions: Option<Permissions>,
    pub link_target: Option<String>,
    pub inside_text: String,
    pub inside_path: PathBuf,
    pub notes: Vec<String>,
}

/// The words for a several-row Properties window inside an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveMultiFacts {
    pub item_count: String,
    pub type_tally: String,
    pub size_text: String,
    pub packed_text: Option<String>,
    pub inside_text: String,
    pub inside_path: PathBuf,
}

/// The words for the archive as a whole, shown from inside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveSummaryFacts {
    pub name: String,
    pub format: &'static str,
    pub path: PathBuf,
    pub size_on_disk: u64,
    pub contents_text: String,
    pub compression_text: String,
    pub encrypted_entries: u64,
    pub modified_text: String,
}

/// The facts for one archive entry, all from the index the tab already listed.
pub fn entry_facts(index: &ArchiveIndex, archive: &Path, entry: &Entry) -> ArchiveEntryFacts {
    let content_type = content_type_for(entry);
    let type_text = match entry.kind {
        EntryKind::Folder => "Folder".to_string(),
        EntryKind::Symlink => match &entry.link_target {
            Some(target) => format!("Symbolic link to {}", target.to_string_lossy()),
            None => "Symbolic link".to_string(),
        },
        EntryKind::File | EntryKind::Other => super::list::type_text(false, Some(&content_type)),
    };

    let (size_text, packed_text) = if entry.is_folder() {
        let totals = fm_core::archive::folder_totals(index, Path::new(&entry.path));
        (
            properties::folder_size_text(
                totals.bytes,
                &properties::contents_text(totals.files, totals.folders),
                false,
            ),
            totals
                .packed
                .map(|packed| properties::packed_size_text(packed, totals.bytes)),
        )
    } else {
        (
            properties::file_size_text(entry.size),
            entry
                .packed_size
                .map(|packed| properties::packed_size_text(packed, entry.size)),
        )
    };

    let inner = inner_parent(entry);
    let archive_name = properties::display_name(archive);
    let mut notes = Vec::new();
    if entry.encrypted {
        notes.push("Encrypted: you'll be asked for the password.".to_string());
    }
    if let Some(warning) = warning(entry) {
        // `warning` puts encryption first; the note above already says it.
        if !entry.encrypted || !warning.contains("password") {
            notes.push(warning);
        }
    }
    if entry.synthesised {
        notes.push("Added by Gimbal: the archive doesn't list this folder itself.".to_string());
    }

    ArchiveEntryFacts {
        name: entry.name().to_string_lossy().into_owned(),
        is_dir: entry.is_folder(),
        content_type,
        type_text,
        size_text,
        packed_text,
        modified_text: archive_date(entry.modified),
        permissions: entry
            .unix_mode
            .map(|mode| properties::permissions(mode, entry.is_folder())),
        link_target: entry
            .link_target
            .as_ref()
            .map(|target| target.to_string_lossy().into_owned()),
        inside_text: properties::inside_text(&archive_name, &inner),
        inside_path: inside_location(archive, &inner),
        notes,
    }
}

/// The facts for several selected entries, summed from the index.
pub fn multi_facts(index: &ArchiveIndex, archive: &Path, entries: &[Entry]) -> ArchiveMultiFacts {
    let summaries: Vec<SummaryItem> = entries
        .iter()
        .map(|entry| SummaryItem {
            is_dir: entry.is_folder(),
            type_description: summary_type(entry),
        })
        .collect();

    let mut size = 0u64;
    let mut packed = Some(0u64);
    for entry in entries {
        let (bytes, entry_packed) = if entry.is_folder() {
            let totals = fm_core::archive::folder_totals(index, Path::new(&entry.path));
            (totals.bytes, totals.packed)
        } else {
            (entry.size, entry.packed_size)
        };
        size = size.saturating_add(bytes);
        packed = match (packed, entry_packed) {
            (Some(sum), Some(part)) => Some(sum.saturating_add(part)),
            _ => None,
        };
    }
    let packed = packed.filter(|_| !entries.is_empty());

    let inner = entries.first().map(inner_parent).unwrap_or_default();
    let archive_name = properties::display_name(archive);
    ArchiveMultiFacts {
        item_count: properties::item_count(&summaries),
        type_tally: properties::type_tally(&summaries),
        size_text: fm_core::preview::format_size(size),
        packed_text: packed.map(|packed| properties::packed_size_text(packed, size)),
        inside_text: properties::inside_text(&archive_name, &inner),
        inside_path: inside_location(archive, &inner),
    }
}

/// The facts for the archive as a whole. `size_on_disk` and `modified` are the
/// archive file's own metadata, read by the caller on the GTK thread.
pub fn summary_facts(
    index: &ArchiveIndex,
    archive: &Path,
    size_on_disk: u64,
    modified: Option<SystemTime>,
) -> ArchiveSummaryFacts {
    let totals = fm_core::archive::archive_totals(index);
    ArchiveSummaryFacts {
        name: properties::display_name(archive),
        format: index.kind().label(),
        path: archive.to_path_buf(),
        size_on_disk,
        contents_text: properties::folder_size_text(
            totals.bytes,
            &properties::contents_text(totals.files, totals.folders),
            false,
        ),
        compression_text: properties::compression_text(totals.bytes, size_on_disk),
        encrypted_entries: totals.encrypted,
        modified_text: archive_date(modified),
    }
}

fn summary_type(entry: &Entry) -> String {
    if entry.is_folder() {
        return "Folder".to_string();
    }
    if entry.kind == EntryKind::Symlink {
        return "Symbolic link".to_string();
    }
    let content_type = content_type_for(entry);
    let description = gio::content_type_get_description(&content_type);
    if description.is_empty() {
        content_type
    } else {
        description.to_string()
    }
}

fn inner_parent(entry: &Entry) -> PathBuf {
    if entry.unsafe_path {
        return PathBuf::new();
    }
    Path::new(&entry.path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn inside_location(archive: &Path, inner: &Path) -> PathBuf {
    if inner.as_os_str().is_empty() {
        archive.to_path_buf()
    } else {
        archive.join(inner)
    }
}

fn archive_date(time: Option<SystemTime>) -> String {
    time.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .map(|seconds| properties::date_text(Some(seconds)))
        .unwrap_or_else(|| "—".to_string())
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
        // A1's index can answer a name match, but the search page is built
        // around the filesystem walker; A2 disables it instead of starting a
        // second search shape.
        "search.open" => Route::Refuse(SEARCH_LATER),
        // These read or write real paths and have no archive meaning even
        // after A3. Copy, Copy To… and Open With now work on rows.
        "file.set-default-app" | "file.open-as-admin" => Route::Refuse(NOT_AVAILABLE),
        _ => Route::Allow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::archive::{ArchiveKind, CreateOptions, ReadOptions, create};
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
        let index = fm_core::archive::list(&dest, &ReadOptions::default(), &|| false).unwrap();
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
        Arc::new(fm_core::archive::list(&dest, &ReadOptions::default(), &|| false).unwrap())
    }

    fn properties_zip(name: &str) -> (PathBuf, PathBuf, ArchiveIndex) {
        let root = scratch(name);
        let source = root.join("source");
        std::fs::create_dir_all(source.join("docs/deep")).unwrap();
        std::fs::write(source.join("docs/a.txt"), b"hello").unwrap();
        std::fs::write(source.join("docs/b.txt"), b"world!").unwrap();
        std::fs::write(source.join("docs/deep/c.txt"), b"deep").unwrap();
        std::fs::write(source.join("root.txt"), b"root").unwrap();
        std::os::unix::fs::symlink("root.txt", source.join("link")).unwrap();
        let zip = root.join("photos.zip");
        create(
            ArchiveKind::Zip,
            &[
                source.join("docs"),
                source.join("root.txt"),
                source.join("link"),
            ],
            &source,
            &zip,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let index = fm_core::archive::list(&zip, &ReadOptions::default(), &|| false).unwrap();
        (root, zip, index)
    }

    #[test]
    fn a_file_entry_has_its_size_type_packed_modified_permissions_and_inside() {
        let (root, zip, index) = properties_zip("facts-file");
        let entry = index.entry(Path::new("root.txt")).unwrap();
        let facts = entry_facts(&index, &zip, entry);
        assert_eq!(facts.name, "root.txt");
        assert!(!facts.is_dir);
        assert_eq!(facts.size_text, properties::file_size_text(4));
        assert!(
            facts
                .packed_text
                .as_deref()
                .is_some_and(|text| text.contains("packed ("))
        );
        assert_ne!(facts.modified_text, "—");
        assert!(facts.permissions.is_some());
        assert_eq!(facts.permissions.as_ref().unwrap().octal.len(), 4);
        assert_eq!(facts.inside_text, "photos.zip");
        assert_eq!(facts.inside_path, zip);
        assert!(facts.notes.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_entry_totals_its_contents_from_the_index() {
        let (root, zip, index) = properties_zip("facts-folder");
        let entry = index.entry(Path::new("docs")).unwrap();
        let facts = entry_facts(&index, &zip, entry);
        assert!(facts.is_dir);
        assert_eq!(facts.type_text, "Folder");
        assert_eq!(
            facts.size_text,
            properties::folder_size_text(15, "3 files, 1 folder", false)
        );
        assert!(facts.packed_text.is_some());
        assert_eq!(facts.inside_text, "photos.zip");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_names_its_target_and_never_follows_it() {
        let (root, zip, index) = properties_zip("facts-link");
        let entry = index.entry(Path::new("link")).unwrap();
        let facts = entry_facts(&index, &zip, entry);
        assert_eq!(facts.type_text, "Symbolic link to root.txt");
        assert_eq!(facts.link_target.as_deref(), Some("root.txt"));
        assert!(!facts.is_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_encrypted_entry_says_a_password_will_be_asked_for() {
        let root = scratch("facts-encrypted");
        let path = root.join("enc.zip");
        std::fs::write(
            &path,
            include_bytes!("../../../fm-core/src/archive/fixtures/enc.zip"),
        )
        .unwrap();
        let index = fm_core::archive::list(&path, &ReadOptions::default(), &|| false).unwrap();
        let entry = index
            .children("")
            .iter()
            .find(|entry| entry.encrypted)
            .expect("the fixture holds an encrypted entry");
        let facts = entry_facts(&index, &path, entry);
        assert!(
            facts
                .notes
                .contains(&"Encrypted: you'll be asked for the password.".to_string())
        );
        assert!(
            !facts
                .notes
                .iter()
                .any(|note| note.contains("password-protected"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_synthesised_folder_says_the_archive_never_listed_it() {
        let root = scratch("facts-synthesised");
        let source = root.join("source");
        std::fs::create_dir_all(source.join("one/two")).unwrap();
        std::fs::write(source.join("one/two/three.txt"), b"deep").unwrap();
        let zip = root.join("a.zip");
        create(
            ArchiveKind::Zip,
            &[source.join("one/two/three.txt")],
            &source,
            &zip,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let index = fm_core::archive::list(&zip, &ReadOptions::default(), &|| false).unwrap();
        let entry = index
            .entry(Path::new("one"))
            .expect("the synthesised parent");
        assert!(entry.synthesised);
        let facts = entry_facts(&index, &zip, entry);
        assert!(facts.notes.contains(
            &"Added by Gimbal: the archive doesn't list this folder itself.".to_string()
        ));
        assert_eq!(
            facts.size_text,
            properties::folder_size_text(4, "1 file, 1 folder", false)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_entry_without_a_mode_or_time_reads_not_stored_and_a_dash() {
        let (root, zip, index) = properties_zip("facts-bare");
        let mut entry = index.entry(Path::new("root.txt")).unwrap().clone();
        entry.unix_mode = None;
        entry.modified = None;
        let facts = entry_facts(&index, &zip, &entry);
        assert!(facts.permissions.is_none());
        assert_eq!(facts.modified_text, "—");
        assert!(facts.packed_text.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tar_entry_has_no_packed_row() {
        let root = scratch("facts-tar");
        let source = root.join("source");
        std::fs::create_dir_all(source.join("docs")).unwrap();
        std::fs::write(source.join("docs/a.txt"), b"hello").unwrap();
        let tar = root.join("a.tar.gz");
        create(
            ArchiveKind::TarGz,
            &[source.join("docs")],
            &source,
            &tar,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let index = fm_core::archive::list(&tar, &ReadOptions::default(), &|| false).unwrap();
        let entry = index.entry(Path::new("docs")).unwrap();
        let facts = entry_facts(&index, &tar, entry);
        assert!(facts.packed_text.is_none());
        let file = index.entry(Path::new("docs/a.txt")).unwrap();
        assert!(entry_facts(&index, &tar, file).packed_text.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_archive_summary_counts_everything_and_reports_compression() {
        let (root, zip, index) = properties_zip("facts-summary");
        let metadata = std::fs::metadata(&zip).unwrap();
        let facts = summary_facts(&index, &zip, metadata.len(), metadata.modified().ok());
        assert_eq!(facts.name, "photos.zip");
        assert_eq!(facts.format, "ZIP");
        assert_eq!(facts.path, zip);
        assert!(facts.size_on_disk > 0);
        assert_eq!(
            facts.contents_text,
            properties::folder_size_text(19, "5 files, 2 folders", false)
        );
        assert!(facts.compression_text.starts_with("Compressed to "));
        assert_eq!(facts.encrypted_entries, 0);
        assert_ne!(facts.modified_text, "—");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn several_entries_sum_their_sizes_and_packed_sizes() {
        let (root, zip, index) = properties_zip("facts-multi");
        let entries: Vec<Entry> = ["docs/a.txt", "docs/b.txt"]
            .iter()
            .map(|path| index.entry(Path::new(path)).unwrap().clone())
            .collect();
        let facts = multi_facts(&index, &zip, &entries);
        assert_eq!(facts.item_count, "2 items: 2 files");
        assert!(facts.type_tally.contains('2'));
        assert_eq!(facts.size_text, fm_core::preview::format_size(11));
        assert!(facts.packed_text.is_some());
        assert_eq!(facts.inside_text, "photos.zip › docs");
        assert_eq!(facts.inside_path, zip.join("docs"));
        let _ = std::fs::remove_dir_all(&root);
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
        let index = fm_core::archive::list(&zip, &ReadOptions::default(), &|| false).unwrap();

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
        let index = fm_core::archive::list(&encrypted, &ReadOptions::default(), &|| false).unwrap();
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
    fn an_encrypted_selection_is_locked_until_the_window_unlocks_it() {
        let root = scratch("locked-selection");
        let encrypted = root.join("enc.zip");
        std::fs::write(
            &encrypted,
            include_bytes!("../../../fm-core/src/archive/fixtures/enc.zip"),
        )
        .unwrap();
        let index = fm_core::archive::list(&encrypted, &ReadOptions::default(), &|| false).unwrap();
        assert!(locked_selection(false, &index, &[]));
        assert!(!locked_selection(true, &index, &[]));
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
        for command in ["file.set-default-app", "file.open-as-admin"] {
            assert_eq!(route(command), Route::Refuse(NOT_AVAILABLE), "{command}");
        }
        assert_eq!(route("search.open"), Route::Refuse(SEARCH_LATER));
        for command in [
            "file.copy",
            "file.copy-to-clipboard",
            "file.open",
            "file.open-with",
            "file.properties",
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
