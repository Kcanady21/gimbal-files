// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps one GVfs file per shared mount alive for the whole process.
//!
//! Every `admin://` file shares one interned `GMountSpec`, and so does every
//! `trash://` file (`g_mount_spec_get_unique_for`, GVfs
//! `client/gdaemonfile.c:119`). GVfs's `g_mount_spec_unref`
//! (`common/gmountspec.c:239`) drops the count to 0 before it takes the lock
//! that removes the spec from the shared table, so another thread can ref a
//! spec that is being freed. Two threads making and dropping such files at
//! the same moment then crash (`docs/notes/P2az.md`, "Follow-up (Nov 30)").
//! The code is the same in every GVfs release up to 1.62.0 and on master.
//!
//! Holding one file of each kind for the process means the count never
//! reaches 0, so the free never happens. Every place fm-core builds an
//! `admin://` or `trash://` file calls the matching function first, and the
//! app holds both at startup.

use std::sync::OnceLock;

use crate::fileops::trash::TRASH_ROOT_URI;

/// The `admin://` mount's root. Any URI of the mount shares its spec.
const ADMIN_ROOT_URI: &str = "admin:///";

static ADMIN: OnceLock<gio::File> = OnceLock::new();
static TRASH: OnceLock<gio::File> = OnceLock::new();

/// Holds the `admin://` mount spec. Cheap after the first call.
pub fn hold_admin() -> &'static gio::File {
    ADMIN.get_or_init(|| gio::File::for_uri(ADMIN_ROOT_URI))
}

/// Holds the `trash://` mount spec. Cheap after the first call.
pub fn hold_trash() -> &'static gio::File {
    TRASH.get_or_init(|| gio::File::for_uri(TRASH_ROOT_URI))
}

/// Holds both. The app calls this at startup, before any worker thread.
pub fn hold_all() {
    hold_admin();
    hold_trash();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gio::prelude::FileExt;
    use std::path::Path;

    #[test]
    fn the_held_files_are_the_mount_roots() {
        assert_eq!(hold_admin().uri(), ADMIN_ROOT_URI);
        assert_eq!(hold_trash().uri(), TRASH_ROOT_URI);
        // The same object every time, so the hold is never dropped.
        assert!(std::ptr::eq(hold_admin(), hold_admin()));
        assert!(std::ptr::eq(hold_trash(), hold_trash()));
    }

    /// The reproducer from `docs/notes/P2az.md`, through fm-core's own
    /// builders: 8 threads make, read and drop admin and trash files. Without
    /// the hold this crashed the test binary (SIGSEGV or a malloc abort) in
    /// most runs; a crash fails the whole test run.
    #[test]
    fn many_threads_making_and_dropping_gvfs_files_do_not_crash() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 50_000;
        let workers: Vec<_> = (0..THREADS)
            .map(|index| {
                std::thread::spawn(move || {
                    let path = format!("/tmp/gimbal-gvfs-hold-{index}");
                    for _ in 0..ROUNDS {
                        let admin =
                            crate::admin::gfile(Path::new(&path), crate::admin::Scope::Admin);
                        let _ = admin.uri();
                        let trash = crate::fileops::trash::GioTrash::root();
                        let _ = trash.uri();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("a worker thread panicked");
        }
    }
}
