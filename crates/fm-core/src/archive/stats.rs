// SPDX-License-Identifier: GPL-3.0-or-later
//! Totals from an archive index, for the Properties window.
//!
//! A folder inside an archive has no filesystem to walk, so its total comes
//! from the index A1 already built. Nothing here reads the archive.

use std::path::{Path, PathBuf};

use super::{ArchiveIndex, EntryKind};

/// What one folder inside an archive holds, counting everything below it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// The unpacked size of every file below the folder.
    pub bytes: u64,
    /// Every non-folder entry below it, links included.
    pub files: u64,
    pub folders: u64,
    /// The packed size of the same files, only when every one records one
    /// (zip does; tar and 7z do not).
    pub packed: Option<u64>,
    /// How many of those files are encrypted.
    pub encrypted: u64,
}

/// The totals for one folder inside an archive, or for its root when `folder`
/// is empty. A folder the index does not know has no totals.
pub fn folder_totals(index: &ArchiveIndex, folder: impl AsRef<Path>) -> Totals {
    let mut totals = Totals::default();
    let mut packed = Some(0u64);
    let mut has_file = false;
    let mut stack = vec![folder.as_ref().to_path_buf()];

    while let Some(folder) = stack.pop() {
        for entry in index.children(&folder) {
            match entry.kind {
                EntryKind::Folder => {
                    totals.folders = totals.folders.saturating_add(1);
                    stack.push(PathBuf::from(&entry.path));
                }
                EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                    totals.files = totals.files.saturating_add(1);
                    totals.bytes = totals.bytes.saturating_add(entry.size);
                    if entry.encrypted {
                        totals.encrypted = totals.encrypted.saturating_add(1);
                    }
                    if entry.kind == EntryKind::File {
                        has_file = true;
                        packed = match (packed, entry.packed_size) {
                            (Some(sum), Some(size)) => Some(sum.saturating_add(size)),
                            _ => None,
                        };
                    }
                }
            }
        }
    }

    totals.packed = if has_file { packed } else { None };
    totals
}

/// The totals for the whole archive, including entries stored under an unsafe
/// name that the index keeps at the root.
pub fn archive_totals(index: &ArchiveIndex) -> Totals {
    folder_totals(index, "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{ArchiveKind, ArchiveLimits, CreateOptions, create, list};

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gimbal-p2bg-stats-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch");
        path
    }

    fn build_kind(root: &Path, base: &Path, kind: ArchiveKind, sources: &[PathBuf]) -> PathBuf {
        let name = match kind {
            ArchiveKind::Zip => "a.zip",
            ArchiveKind::TarGz => "a.tar.gz",
            _ => panic!("this test builds zip or tar.gz"),
        };
        let archive = root.join(name);
        create(
            kind,
            sources,
            base,
            &archive,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .expect("create");
        archive
    }

    fn names_source(root: &Path) -> PathBuf {
        let source = root.join("source");
        std::fs::create_dir_all(source.join("docs/deep")).expect("folders");
        std::fs::write(source.join("docs/a.txt"), b"abc").expect("a");
        std::fs::write(source.join("docs/b.txt"), b"abcde").expect("b");
        std::fs::write(source.join("docs/deep/c.txt"), b"abcdefg").expect("c");
        std::fs::write(source.join("root.txt"), b"hi").expect("root");
        source
    }

    #[test]
    fn a_folder_totals_everything_below_it_and_the_archive_totals_everything() {
        let root = scratch("zip");
        let source = names_source(&root);
        let archive = build_kind(
            &root,
            &source,
            ArchiveKind::Zip,
            &[source.join("docs"), source.join("root.txt")],
        );
        let index = list(&archive, &ArchiveLimits::default(), &|| false).expect("index");

        let docs = folder_totals(&index, "docs");
        assert_eq!(docs.bytes, 15);
        assert_eq!(docs.files, 3);
        assert_eq!(docs.folders, 1);
        assert!(docs.packed.is_some());
        assert_eq!(docs.encrypted, 0);

        let all = archive_totals(&index);
        assert_eq!(all.bytes, 17);
        assert_eq!(all.files, 4);
        assert_eq!(all.folders, 2);
        assert!(all.packed.is_some());

        let unknown = folder_totals(&index, "missing");
        assert_eq!(unknown, Totals::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tar_does_not_record_a_packed_total() {
        let root = scratch("tar");
        let source = names_source(&root);
        let archive = build_kind(&root, &source, ArchiveKind::TarGz, &[source.join("docs")]);
        let index = list(&archive, &ArchiveLimits::default(), &|| false).expect("index");
        let docs = folder_totals(&index, "docs");
        assert_eq!(docs.bytes, 15);
        assert_eq!(docs.packed, None);
        assert_eq!(archive_totals(&index).packed, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_with_no_files_has_no_packed_total() {
        let root = scratch("empty");
        let source = root.join("source");
        std::fs::create_dir_all(source.join("docs/deep")).expect("folders");
        let archive = build_kind(&root, &source, ArchiveKind::Zip, &[source.join("docs")]);
        let index = list(&archive, &ArchiveLimits::default(), &|| false).expect("index");
        let docs = folder_totals(&index, "docs");
        assert_eq!(docs.files, 0);
        assert_eq!(docs.folders, 1);
        assert_eq!(docs.packed, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn encrypted_entries_are_counted() {
        let root = scratch("encrypted");
        let encrypted = root.join("enc.zip");
        std::fs::write(&encrypted, include_bytes!("fixtures/enc.zip")).expect("fixture");
        let index = list(&encrypted, &ArchiveLimits::default(), &|| false).expect("index");
        assert!(archive_totals(&index).encrypted >= 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
