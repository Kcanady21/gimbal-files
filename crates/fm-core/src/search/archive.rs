// SPDX-License-Identifier: GPL-3.0-or-later
//! A [`SearchSource`] over one archive's table of contents.
//!
//! The walker sees through-paths: the archive's own path followed by a path
//! inside it (`~/Downloads/a.zip/docs/2024`). `resolve_root`, `read_dir` and
//! `lstat` answer from an [`ArchiveIndex`] instead of the filesystem, so the
//! same matcher, ranking, limits, batching and cancellation serve an archive.
//!
//! The index is either one the caller already has (the UI's cache, an `Arc`
//! cloned and never re-read) or listed lazily on the search worker the first
//! time the walk asks for it. A 7z whose file names are encrypted can make that
//! first listing need a password; the problem is recorded on the shared cell
//! the UI passed in, so the window can ask and resubmit.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use crate::archive::{
    ArchiveError, ArchiveIndex, ArchiveLimits, Entry, EntryKind as ArchiveEntryKind, Password,
    PasswordProblem, ReadOptions,
};
use crate::folder_size::{DirReader, EntryKind, EntryMeta};

use super::{MatchDetails, SearchSource};

/// One device for the whole archive, so the walker's stay-on-device rule holds.
const ARCHIVE_DEVICE: u64 = 1;
/// The high bit marks a synthesised folder's hashed inode apart from a real
/// entry's ordinal.
const SYNTHESISED_INODE: u64 = 1 << 63;

/// A search source over one archive's index.
pub struct ArchiveSearchSource {
    archive: PathBuf,
    state: Mutex<IndexState>,
    password: Option<Password>,
    problem: Arc<Mutex<Option<PasswordProblem>>>,
}

enum IndexState {
    /// The caller's cached index; no read is ever started.
    Ready(Arc<ArchiveIndex>),
    /// Nothing yet: the first `resolve_root`, `read_dir` or `lstat` lists it.
    Deferred,
    /// Listing failed; every later call returns the same sentence.
    Failed(String),
}

impl ArchiveSearchSource {
    /// A source over an index the caller already parsed.
    pub fn ready(archive: PathBuf, index: Arc<ArchiveIndex>) -> Self {
        Self {
            archive,
            state: Mutex::new(IndexState::Ready(index)),
            password: None,
            problem: Arc::new(Mutex::new(None)),
        }
    }

    /// A source that lists `archive` on its first use. `password` is the
    /// window's unlocked password, when it has one; `problem` receives the
    /// password problem when the listing needs the prompt.
    pub fn deferred(
        archive: PathBuf,
        password: Option<Password>,
        problem: Arc<Mutex<Option<PasswordProblem>>>,
    ) -> Self {
        Self {
            archive,
            state: Mutex::new(IndexState::Deferred),
            password,
            problem,
        }
    }

    /// The archive file this source reads.
    pub fn archive(&self) -> &Path {
        &self.archive
    }

    fn index(&self) -> io::Result<Arc<ArchiveIndex>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match &*state {
            IndexState::Ready(index) => return Ok(index.clone()),
            IndexState::Failed(message) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, message.clone()));
            }
            IndexState::Deferred => {}
        }
        let limits = ArchiveLimits::default();
        let options = self.password.as_ref().map_or_else(
            || ReadOptions::new(limits),
            |password| ReadOptions::with_password(limits, password),
        );
        let listed = crate::archive::list(&self.archive, &options, &|| false);
        match listed {
            Ok(index) => {
                let index = Arc::new(index);
                *state = IndexState::Ready(index.clone());
                Ok(index)
            }
            Err(error) => {
                if let Some(problem) = error.password_problem() {
                    *self
                        .problem
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner()) = Some(problem);
                }
                let kind = match error {
                    ArchiveError::PasswordNeeded { .. } | ArchiveError::WrongPassword { .. } => {
                        io::ErrorKind::PermissionDenied
                    }
                    _ => io::ErrorKind::InvalidData,
                };
                let message = error.to_string();
                *state = IndexState::Failed(message.clone());
                Err(io::Error::new(kind, message))
            }
        }
    }

    /// The `archive + inner path` split for one through-path. A path that does
    /// not run through this archive is refused.
    fn inner(&self, path: &Path) -> io::Result<PathBuf> {
        match crate::archive::split_location(path, |candidate| candidate == self.archive) {
            Some((archive, inner)) if archive == self.archive => Ok(inner),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the path is not inside this archive",
            )),
        }
    }
}

impl SearchSource for ArchiveSearchSource {
    fn resolve_root(&self, root: &Path) -> io::Result<PathBuf> {
        let inner = self.inner(root)?;
        if inner.as_os_str().is_empty() {
            return Ok(root.to_path_buf());
        }
        let index = self.index()?;
        match entry_at(&index, &inner) {
            Some(entry) if entry.is_folder() => Ok(root.to_path_buf()),
            Some(_) => Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "the archive root is not a folder",
            )),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the archive has no such folder",
            )),
        }
    }

    fn lstat(&self, path: &Path) -> io::Result<EntryMeta> {
        let inner = self.inner(path)?;
        if inner.as_os_str().is_empty() {
            return Ok(EntryMeta {
                device: ARCHIVE_DEVICE,
                inode: 0,
                size: 0,
                blocks: 0,
                nlink: 1,
                kind: EntryKind::Directory,
                modified_sec: 0,
                modified_nsec: 0,
            });
        }
        let index = self.index()?;
        let entry = entry_at(&index, &inner).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the archive has no such entry")
        })?;
        Ok(meta_for(entry, &inner))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Box<dyn DirReader + '_>> {
        let inner = self.inner(path)?;
        let index = self.index()?;
        let children = index
            .children(&inner)
            .iter()
            .map(|entry| self.archive.join(&entry.path))
            .collect();
        Ok(Box::new(ArchiveReader {
            children,
            position: 0,
        }))
    }

    fn details(&self, path: &Path) -> MatchDetails {
        let mut details = MatchDetails {
            archived: true,
            ..MatchDetails::default()
        };
        let Ok(inner) = self.inner(path) else {
            return details;
        };
        let Ok(index) = self.index() else {
            return details;
        };
        let Some(entry) = entry_at(&index, &inner) else {
            return details;
        };
        details.warning = entry.warning();
        details.modified_sec = entry
            .modified
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_secs()).ok());
        details
    }
}

/// An archive folder's children, already turned into through-paths.
struct ArchiveReader {
    children: Vec<PathBuf>,
    position: usize,
}

impl DirReader for ArchiveReader {
    fn next_entry(&mut self) -> Option<io::Result<PathBuf>> {
        let path = self.children.get(self.position)?.clone();
        self.position += 1;
        Some(Ok(path))
    }
}

/// The entry one inner path names. [`ArchiveIndex::entry`] deliberately finds
/// only safe names, so an unsafe entry kept at the root is looked up there by
/// its exact stored path (A2's rule).
fn entry_at<'a>(index: &'a ArchiveIndex, inner: &Path) -> Option<&'a Entry> {
    index.entry(inner).or_else(|| {
        index
            .children("")
            .iter()
            .find(|entry| entry.unsafe_path && Path::new(&entry.path) == inner)
    })
}

fn meta_for(entry: &Entry, inner: &Path) -> EntryMeta {
    let kind = match entry.kind {
        ArchiveEntryKind::Folder => EntryKind::Directory,
        ArchiveEntryKind::File => EntryKind::File,
        ArchiveEntryKind::Symlink => EntryKind::Symlink,
        ArchiveEntryKind::Other => EntryKind::Other,
    };
    let size = if entry.is_folder() { 0 } else { entry.size };
    let (modified_sec, modified_nsec) = entry
        .modified
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since| {
            (
                i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
                i64::from(since.subsec_nanos()),
            )
        })
        .unwrap_or((0, 0));
    EntryMeta {
        device: ARCHIVE_DEVICE,
        inode: inode_for(entry, inner),
        size,
        blocks: size.div_ceil(512),
        nlink: 1,
        kind,
        modified_sec,
        modified_nsec,
    }
}

/// Real entries use their archive order; the archive may not repeat one. A
/// synthesised folder has no order, so a stable hash of its inner path keeps
/// every folder distinct (the walker uses the pair to stop a loop).
fn inode_for(entry: &Entry, inner: &Path) -> u64 {
    if entry.synthesised {
        SYNTHESISED_INODE | (fnv(inner.as_os_str().as_encoded_bytes()) & !SYNTHESISED_INODE)
    } else {
        u64::from(entry.ordinal) + 1
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
