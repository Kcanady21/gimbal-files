// SPDX-License-Identifier: GPL-3.0-or-later
//! Turning a format's raw entry list into the folder-by-folder index.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::SystemTime;

use super::path::{self, Placement};
use super::{ArchiveIndex, ArchiveKind, Entry, EntryKind};

/// Where each folder's children start in [`ArchiveIndex::entries`], and how
/// many there are.
pub(crate) type Children = HashMap<OsString, (usize, usize)>;

/// The first entry with a given path.
pub(crate) type ByPath = HashMap<OsString, usize>;

/// One entry exactly as a format read it, before the index places it.
#[derive(Debug, Clone)]
pub(crate) struct RawEntry {
    pub(crate) placement: Placement,
    pub(crate) kind: EntryKind,
    pub(crate) link_target: Option<OsString>,
    pub(crate) size: u64,
    pub(crate) packed_size: Option<u64>,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) unix_mode: Option<u32>,
    pub(crate) encrypted: bool,
    pub(crate) unsupported: Option<String>,
    /// The position in the archive's own order of the entry with its data. A
    /// tar stores a file with several names once, so all of them have the same.
    pub(crate) ordinal: u32,
}

impl RawEntry {
    fn folder(path: &OsStr) -> Self {
        RawEntry {
            placement: Placement::Safe(path.to_os_string()),
            kind: EntryKind::Folder,
            link_target: None,
            size: 0,
            packed_size: None,
            modified: None,
            unix_mode: None,
            encrypted: false,
            unsupported: None,
            ordinal: u32::MAX,
        }
    }

    fn into_entry(self, unsafe_path: bool, synthesised: bool) -> Entry {
        let path = match self.placement {
            Placement::Safe(path) | Placement::Unsafe(path) => path,
        };
        Entry {
            path,
            kind: self.kind,
            link_target: self.link_target,
            size: self.size,
            packed_size: self.packed_size,
            modified: self.modified,
            unix_mode: self.unix_mode,
            encrypted: self.encrypted,
            unsafe_path,
            synthesised,
            unsupported: self.unsupported,
            ordinal: self.ordinal,
        }
    }
}

impl ArchiveIndex {
    pub(crate) fn build(kind: ArchiveKind, mut raw: Vec<RawEntry>) -> Self {
        // `./` (from `tar -C dir .`) is the root itself; without this it is
        // listed as an unsafe entry and every extract reports it refused.
        raw.retain(|entry| {
            !(entry.kind == EntryKind::Folder
                && matches!(&entry.placement, Placement::Unsafe(name)
                    if path::names_the_root(name.as_bytes())))
        });
        // `tar -r` and `tar -u` append a file that changed under the name it
        // has already. The last one is the current one, as `tar` extracts it.
        let mut last: HashMap<OsString, usize> = HashMap::new();
        for (position, entry) in raw.iter().enumerate() {
            if let Placement::Safe(path) = &entry.placement {
                last.insert(path.clone(), position);
            }
        }
        let mut position = 0;
        raw.retain(|entry| {
            position += 1;
            match &entry.placement {
                Placement::Safe(path) => last.get(path) == Some(&(position - 1)),
                Placement::Unsafe(_) => true,
            }
        });
        // Every folder the archive names, plus the root. Synthesised folders
        // are added for any missing ancestor below.
        let mut folders: BTreeMap<OsString, RawEntry> = BTreeMap::new();
        folders.insert(OsString::new(), RawEntry::folder(OsStr::new("")));

        for entry in &raw {
            if entry.kind == EntryKind::Folder
                && let Placement::Safe(path) = &entry.placement
            {
                folders.entry(path.clone()).or_insert_with(|| entry.clone());
            }
        }

        for entry in &raw {
            if let Placement::Safe(path) = &entry.placement {
                for ancestor in path::ancestors(path) {
                    folders
                        .entry(ancestor.to_os_string())
                        .or_insert_with(|| RawEntry::folder(ancestor));
                }
            }
        }

        // Real children by the folder that holds them, and the unsafe ones,
        // which all hang off the root under their raw names.
        let mut by_parent: HashMap<OsString, Vec<RawEntry>> = HashMap::new();
        let mut unsafe_root: Vec<RawEntry> = Vec::new();
        for entry in raw {
            match &entry.placement {
                Placement::Safe(path) => {
                    if entry.kind == EntryKind::Folder {
                        // Emitted through `folders` so a folder is never listed
                        // twice for the same path.
                        continue;
                    }
                    let parent = path::parent(path)
                        .map(OsStr::to_os_string)
                        .unwrap_or_default();
                    by_parent.entry(parent).or_default().push(entry);
                }
                Placement::Unsafe(_) => unsafe_root.push(entry),
            }
        }

        let mut subfolders: HashMap<OsString, Vec<OsString>> = HashMap::new();
        for path in folders.keys() {
            if path.is_empty() {
                continue;
            }
            let parent = path::parent(path)
                .map(OsStr::to_os_string)
                .unwrap_or_default();
            subfolders.entry(parent).or_default().push(path.clone());
        }

        let mut entries: Vec<Entry> =
            Vec::with_capacity(folders.len() + by_parent.values().map(Vec::len).sum::<usize>());
        let mut children: Children = HashMap::new();
        let mut by_path: ByPath = HashMap::new();

        // Breadth-first from the root: each folder's children are written in
        // one run, so `children` is a pair of bounds rather than a filter.
        let mut queue: VecDeque<OsString> = VecDeque::new();
        queue.push_back(OsString::new());
        while let Some(folder) = queue.pop_front() {
            let start = entries.len();
            let mut kids: Vec<Entry> = Vec::new();

            if folder.is_empty() {
                kids.extend(
                    unsafe_root
                        .drain(..)
                        .map(|entry| entry.into_entry(true, false)),
                );
            }
            if let Some(real) = by_parent.remove(&folder) {
                kids.extend(real.into_iter().map(|entry| entry.into_entry(false, false)));
            }
            for sub in subfolders.remove(&folder).unwrap_or_default() {
                let Some(entry) = folders.remove(&sub) else {
                    continue;
                };
                let synthesised = entry.ordinal == u32::MAX;
                kids.push(entry.into_entry(false, synthesised));
                queue.push_back(sub);
            }

            kids.sort_by(|left, right| left.path.cmp(&right.path));
            for (offset, entry) in kids.iter().enumerate() {
                by_path.entry(entry.path.clone()).or_insert(start + offset);
            }
            children.insert(folder, (start, kids.len()));
            entries.extend(kids);
        }

        ArchiveIndex {
            kind,
            entries,
            children,
            by_path,
        }
    }

    /// The format this index came from.
    pub fn kind(&self) -> ArchiveKind {
        self.kind
    }

    /// The direct children of a folder inside the archive, or an empty slice
    /// when the folder has none.
    pub fn children(&self, inner_path: impl AsRef<Path>) -> &[Entry] {
        let key = inner_path.as_ref().as_os_str();
        match self.children.get(key) {
            Some(&(start, len)) => &self.entries[start..start + len],
            None => &[],
        }
    }

    /// The first entry with `path`, or `None`.
    pub fn entry(&self, path: &Path) -> Option<&Entry> {
        let raw = path.as_os_str();
        if let Some(&position) = self.by_path.get(raw) {
            return Some(&self.entries[position]);
        }
        match path::place(raw.as_bytes(), super::path::NameRules::SlashOnly) {
            Placement::Safe(path) => self
                .by_path
                .get(&path)
                .map(|&position| &self.entries[position]),
            Placement::Unsafe(_) => None,
        }
    }

    /// Whether a selection touches an encrypted entry. A folder counts when
    /// anything below it is encrypted; an empty selection means the whole
    /// archive. The UI asks before a job, and the planner refuses without a
    /// password, so the question comes before anything is unpacked.
    pub fn touches_encrypted(&self, selection: &[OsString]) -> bool {
        if selection.is_empty() {
            return self.entries.iter().any(|entry| entry.encrypted);
        }
        selection.iter().any(|name| {
            let mut prefix = name.clone();
            prefix.push("/");
            let prefix = prefix.as_os_str().as_encoded_bytes();
            self.entries.iter().any(|entry| {
                entry.encrypted
                    && (entry.path == *name
                        || entry
                            .path
                            .as_os_str()
                            .as_encoded_bytes()
                            .starts_with(prefix))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(path: &str, kind: EntryKind, ordinal: u32) -> RawEntry {
        RawEntry {
            placement: path::place(path.as_bytes(), path::NameRules::SlashOnly),
            kind,
            link_target: None,
            size: 0,
            packed_size: None,
            modified: None,
            unix_mode: None,
            encrypted: false,
            unsupported: None,
            ordinal,
        }
    }

    fn paths(index: &ArchiveIndex, folder: &str) -> Vec<String> {
        index
            .children(folder)
            .iter()
            .map(|entry| entry.path.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn children_are_grouped_and_sorted() {
        let index = ArchiveIndex::build(
            ArchiveKind::Zip,
            vec![
                raw("b.txt", EntryKind::File, 0),
                raw("a/z.txt", EntryKind::File, 1),
                raw("a/b.txt", EntryKind::File, 2),
            ],
        );
        assert_eq!(paths(&index, ""), ["a", "b.txt"]);
        assert_eq!(paths(&index, "a"), ["a/b.txt", "a/z.txt"]);
        assert!(index.children("a").iter().all(|entry| !entry.synthesised));
    }

    #[test]
    fn a_name_stored_twice_is_listed_once_as_it_was_last() {
        let index = ArchiveIndex::build(
            ArchiveKind::Tar,
            vec![
                raw("notes", EntryKind::Folder, 0),
                raw("notes/a.txt", EntryKind::File, 1),
                raw("notes/b.txt", EntryKind::File, 2),
                raw("./notes/a.txt", EntryKind::File, 3),
                raw("notes", EntryKind::Folder, 4),
            ],
        );
        assert_eq!(paths(&index, ""), ["notes"]);
        assert_eq!(paths(&index, "notes"), ["notes/a.txt", "notes/b.txt"]);
        assert_eq!(index.children("notes")[0].ordinal, 3);
        assert_eq!(index.children("")[0].ordinal, 4);
    }

    #[test]
    fn missing_folders_are_synthesised() {
        let index = ArchiveIndex::build(
            ArchiveKind::Tar,
            vec![raw("one/two/three.txt", EntryKind::File, 0)],
        );
        assert_eq!(paths(&index, ""), ["one"]);
        let one = index.entry(std::path::Path::new("one")).unwrap();
        assert!(one.synthesised);
        assert!(!index.children("one/two")[0].synthesised);
    }

    #[test]
    fn unsafe_names_hang_off_the_root() {
        let index = ArchiveIndex::build(
            ArchiveKind::Zip,
            vec![
                raw("../evil", EntryKind::File, 0),
                raw("ok.txt", EntryKind::File, 1),
            ],
        );
        assert_eq!(paths(&index, ""), ["../evil", "ok.txt"]);
        assert!(index.children("")[0].unsafe_path);
        assert_eq!(
            index.entry(std::path::Path::new("../evil")).unwrap().name(),
            "../evil"
        );
    }
}
