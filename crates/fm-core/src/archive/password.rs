// SPDX-License-Identifier: GPL-3.0-or-later
//! Archive passwords, the in-memory store, and the read options that carry
//! one into a format backend.
//!
//! A [`Password`] is deliberately quiet: its `Debug` prints `Password(…)`, it
//! has no `Display`, `Serialize` or comparison against strings, and its bytes
//! are zeroed on drop. Nothing in a [`Request`](crate::fileops::Request), a
//! [`Plan`](crate::fileops::Plan) or a [`Report`](crate::fileops::Report)
//! carries one; the worker reads the process's [`PasswordStore`] by archive
//! key instead.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use zeroize::Zeroizing;

use super::ArchiveLimits;

/// One archive password, kept only in this process's memory.
#[derive(Clone)]
pub struct Password(Zeroizing<Vec<u8>>);

impl Password {
    /// A password from the text the user typed. The bytes are copied into a
    /// buffer that is zeroed when the last clone is dropped.
    pub fn new(text: &str) -> Self {
        Password(Zeroizing::new(text.as_bytes().to_vec()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The password as text, when it is valid UTF-8 (the dialog always gives
    /// UTF-8; a store filled any other way may not).
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(…)")
    }
}

/// Why an archive operation needs the password dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordProblem {
    /// No password was supplied for an encrypted entry or header.
    Needed,
    /// A password was supplied but did not work. For ZipCrypto and 7z the
    /// same failure also covers a damaged archive.
    Wrong { maybe_damaged: bool },
}

/// An archive's identity for password storage: its path, size and mtime. A
/// changed archive no longer matches, so it asks again.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ArchiveKey {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl ArchiveKey {
    pub fn for_path(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// The passwords this process has unlocked, one per archive key. Nothing is
/// written to disk and there is no keyring.
#[derive(Default)]
pub struct PasswordStore {
    entries: Mutex<HashMap<ArchiveKey, Password>>,
}

impl PasswordStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Remember `password` for `path`, replacing the one this archive had.
    /// Returns the key it was filed under, or `None` when the file vanished.
    pub fn insert(&self, path: &Path, password: Password) -> Option<ArchiveKey> {
        let key = ArchiveKey::for_path(path)?;
        if let Ok(mut entries) = self.entries.lock() {
            // One key per path: a stale size or mtime would otherwise keep a
            // password for a file that has since changed.
            entries.retain(|cached, _| cached.path != key.path);
            entries.insert(key.clone(), password);
        }
        Some(key)
    }

    /// The password for `path`, only while its size and mtime still match.
    pub fn get(&self, path: &Path) -> Option<Password> {
        let key = ArchiveKey::for_path(path)?;
        self.entries
            .lock()
            .ok()
            .and_then(|entries| entries.get(&key).cloned())
    }

    pub fn remove(&self, path: &Path) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.retain(|key, _| key.path != path);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for PasswordStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0);
        write!(f, "PasswordStore({count})")
    }
}

/// Limits and, when the user has unlocked it, the password for one read.
///
/// [`Default`] has no password, so listing a zip never asks for one and an
/// encrypted entry is refused with [`ArchiveError::PasswordNeeded`]. A format
/// that encrypts file names (7z) cannot list without one.
///
/// [`ArchiveError::PasswordNeeded`]: super::ArchiveError::PasswordNeeded
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOptions<'a> {
    pub limits: ArchiveLimits,
    pub password: Option<&'a Password>,
}

impl<'a> ReadOptions<'a> {
    pub fn new(limits: ArchiveLimits) -> Self {
        ReadOptions {
            limits,
            password: None,
        }
    }

    pub fn with_password(limits: ArchiveLimits, password: &'a Password) -> Self {
        ReadOptions {
            limits,
            password: Some(password),
        }
    }

    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::UNIX_EPOCH;

    struct Scratch {
        path: PathBuf,
    }

    impl Scratch {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "gimbal-p2bi-password-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("scratch folder");
            Scratch { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn debug_never_prints_the_password() {
        let password = Password::new("sentinel-p2bi");
        assert_eq!(format!("{password:?}"), "Password(…)");
        let options = ReadOptions::with_password(ArchiveLimits::default(), &password);
        assert!(!format!("{options:?}").contains("sentinel-p2bi"));
    }

    #[test]
    fn a_changed_file_asks_again() {
        let scratch = Scratch::new("key");
        let archive = scratch.join("a.zip");
        fs::write(&archive, b"one").unwrap();
        let store = PasswordStore::new();
        store.insert(&archive, Password::new("first"));
        assert!(store.get(&archive).is_some());

        fs::write(&archive, b"a longer archive").unwrap();
        assert!(store.get(&archive).is_none());
        assert_eq!(store.len(), 1, "the stale key is left for a later sweep");

        store.insert(&archive, Password::new("second"));
        assert_eq!(store.len(), 1, "a new password replaces the old key");
        assert!(store.get(&archive).is_some());

        store.remove(&archive);
        assert!(store.get(&archive).is_none());
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn a_missing_file_has_no_key() {
        let missing = std::env::temp_dir().join("gimbal-p2bi-no-such-archive.zip");
        assert!(ArchiveKey::for_path(&missing).is_none());
        let store = PasswordStore::new();
        assert!(store.insert(&missing, Password::new("x")).is_none());
        assert!(store.get(&missing).is_none());
    }

    #[test]
    fn an_empty_password_is_still_a_password() {
        let password = Password::new("");
        assert!(password.is_empty());
        let options = ReadOptions::with_password(ArchiveLimits::default(), &password);
        assert!(options.has_password());
        assert!(!ReadOptions::default().has_password());
    }

    #[test]
    fn the_modified_key_uses_the_files_clock() {
        let scratch = Scratch::new("mtime");
        let archive = scratch.join("a.zip");
        fs::write(&archive, b"one").unwrap();
        let key = ArchiveKey::for_path(&archive).unwrap();
        assert_eq!(key.len, 3);
        assert!(key.modified.is_some());
        assert_eq!(key.path, archive);
    }
}
