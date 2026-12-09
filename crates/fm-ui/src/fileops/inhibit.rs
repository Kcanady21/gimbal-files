// SPDX-License-Identifier: GPL-3.0-or-later
//! Shutdown waits for a running job (P2bn; Kyle, Dec 9, 2026).
//!
//! While a copy, move, delete or resume runs, Gimbal Files holds a logind
//! "delay" inhibitor for shutdown (`org.freedesktop.login1.Manager.Inhibit`,
//! `who = "Gimbal Files"`). A normal shutdown or restart then waits for us,
//! for at most logind's `InhibitDelayMaxSec` (5 s by default), and
//! `systemd-inhibit --list` names the job. When logind announces the
//! shutdown (`PrepareForShutdown(true)`), the job's journal is already
//! current (it's written at every item's change), so the lock is let go at
//! once and the next launch offers to resume. A forced shutdown or a power cut
//! skips all of this; the journal and the hidden partial files cover those.
//!
//! The lock is the file descriptor logind returns; the `UnixFDList` that
//! carries it owns it, and dropping the list closes it (no `unsafe`).

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER: &str = "org.freedesktop.login1.Manager";

/// A held delay inhibitor. Dropping it lets shutdown go ahead.
pub struct Inhibitor {
    _fds: gio::UnixFDList,
    _watch: Option<gio::SignalSubscription>,
}

/// Take the shutdown delay inhibitor, naming `why`, and call `on_shutdown`
/// when logind announces a shutdown. `None` (logged) when logind can't be
/// reached. Never in tests: they must not touch the real system bus.
pub fn take(why: &str, on_shutdown: impl Fn() + 'static) -> Option<Inhibitor> {
    if cfg!(test) {
        return None;
    }
    let bus = match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
        Ok(bus) => bus,
        Err(error) => {
            crate::log!("fileops", "no shutdown inhibitor: {error}");
            return None;
        }
    };
    let parameters = ("shutdown", "Gimbal Files", why, "delay").to_variant();
    let reply = bus.call_with_unix_fd_list_sync(
        Some(LOGIN1),
        LOGIN1_PATH,
        LOGIN1_MANAGER,
        "Inhibit",
        Some(&parameters),
        glib::VariantTy::new("(h)").ok(),
        gio::DBusCallFlags::NONE,
        2000,
        None::<&gio::UnixFDList>,
        gio::Cancellable::NONE,
    );
    let fds = match reply {
        Ok((_, Some(fds))) => fds,
        Ok((_, None)) => {
            crate::log!("fileops", "no shutdown inhibitor: logind returned no lock");
            return None;
        }
        Err(error) => {
            crate::log!("fileops", "no shutdown inhibitor: {error}");
            return None;
        }
    };
    let watch = bus.subscribe_to_signal(
        Some(LOGIN1),
        Some(LOGIN1_MANAGER),
        Some("PrepareForShutdown"),
        Some(LOGIN1_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if signal.parameters.child_value(0).get::<bool>() == Some(true) {
                on_shutdown();
            }
        },
    );
    crate::log!("fileops", "shutdown waits for the job: {why}");
    Some(Inhibitor {
        _fds: fds,
        _watch: Some(watch),
    })
}
