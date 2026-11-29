// SPDX-License-Identifier: GPL-3.0-or-later
//! The desktop's window-control decisions and the one niri adapter.
//!
//! [`window_buttons`] is pure and tested: it turns the desktop's
//! `gtk-decoration-layout`, the compositor's capabilities and the window's
//! own state into the buttons to draw on each side. [`controls`] is the one
//! platform decision underneath: under niri the layout's `maximize` becomes a
//! floating toggle, and Minimize is dropped; elsewhere `maximize` is a real
//! maximize/restore.

use gtk::gdk;
use gtk::gio;
use gtk::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatAction {
    /// niri IPC: `niri msg action toggle-window-floating`.
    NiriToggle,
    /// Maximize or restore the window.
    Maximize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowControls {
    pub float: FloatAction,
}

/// The one platform decision. `niri` is whether `NIRI_SOCKET` is set. The
/// desktop's decoration layout decides which buttons exist (P2ax); this only
/// says what the Float button does where the layout asks for `maximize`.
pub const fn controls(niri: bool) -> WindowControls {
    WindowControls {
        float: if niri {
            FloatAction::NiriToggle
        } else {
            FloatAction::Maximize
        },
    }
}

pub fn niri() -> bool {
    std::env::var_os("NIRI_SOCKET").is_some()
}

pub fn controls_here() -> WindowControls {
    controls(niri())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowButton {
    Minimize,
    /// Maximize or restore, depending on the window's current state.
    Maximize,
    /// niri's floating toggle, drawn where the layout says `maximize`.
    Float,
    Close,
}

/// The window buttons the desktop asks for, split into those before the `:`
/// and those after it (gtk-4.22.4:gtk/gtkwindowcontrols.c:127-161).
///
/// `layout` is `GtkSettings::gtk-decoration-layout`: comma-separated tokens
/// on each side of one `:`. With no colon the whole string applies to both
/// sides, as in GTK. An empty or missing layout draws no buttons. `appmenu`,
/// `menu`, `icon` and unknown tokens are ignored: Gimbal draws only Minimize,
/// Maximize and Close.
///
/// The filters follow GTK's `update_window_buttons` (:307-469): Close needs
/// `deletable`, Maximize needs `resizable`. On top of that, a Minimize or
/// Maximize the compositor does not advertise is dropped
/// (gdk4-0.11.5:src/auto/flags.rs:835-843). `caps = None` means "trust the
/// layout": GDK starts with no capabilities and fills them from the first
/// configure, so an empty set is not a statement that the compositor refuses
/// anything.
///
/// Under niri the `maximize` token becomes the Float button and Minimize is
/// dropped, because niri has no xdg maximize for Gimbal to toggle
/// (`controls`).
pub fn window_buttons(
    layout: Option<&str>,
    caps: Option<gdk::ToplevelCapabilities>,
    resizable: bool,
    deletable: bool,
    niri: bool,
) -> (Vec<WindowButton>, Vec<WindowButton>) {
    let Some(layout) = layout.filter(|layout| !layout.is_empty()) else {
        return (Vec::new(), Vec::new());
    };
    let (left, right) = layout.split_once(':').unwrap_or((layout, layout));
    let caps = caps.filter(|caps| !caps.is_empty());
    let side = |tokens: &str| {
        tokens
            .split(',')
            .filter_map(|token| match token {
                "minimize"
                    if !niri
                        && caps.is_none_or(|caps| {
                            caps.contains(gdk::ToplevelCapabilities::MINIMIZE)
                        }) =>
                {
                    Some(WindowButton::Minimize)
                }
                "maximize" if niri => Some(WindowButton::Float),
                "maximize"
                    if resizable
                        && caps.is_none_or(|caps| {
                            caps.contains(gdk::ToplevelCapabilities::MAXIMIZE)
                        }) =>
                {
                    Some(WindowButton::Maximize)
                }
                "close" if deletable => Some(WindowButton::Close),
                _ => None,
            })
            .collect()
    };
    (side(left), side(right))
}

/// Run the Float button's action for this window.
pub fn toggle_float(window: &gtk::Window, action: FloatAction) {
    match action {
        FloatAction::NiriToggle => toggle_niri_floating(),
        FloatAction::Maximize => {
            if window.is_maximized() {
                window.unmaximize();
            } else {
                window.maximize();
            }
        }
    }
}

fn toggle_niri_floating() {
    let argv = ["niri", "msg", "action", "toggle-window-floating"].map(std::ffi::OsStr::new);
    match gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE) {
        Ok(process) => process.wait_check_async(None::<&gio::Cancellable>, |result| match result {
            Ok(()) => crate::log!("float", "niri toggle-window-floating: exit 0"),
            Err(error) => crate::log!("float", "niri toggle-window-floating failed: {error}"),
        }),
        Err(error) => crate::log!("float", "could not run niri: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn niri_floats_through_ipc() {
        assert_eq!(
            controls(true),
            WindowControls {
                float: FloatAction::NiriToggle
            }
        );
    }

    #[test]
    fn other_desktops_maximize() {
        assert_eq!(
            controls(false),
            WindowControls {
                float: FloatAction::Maximize
            }
        );
    }

    const ALL: gdk::ToplevelCapabilities = gdk::ToplevelCapabilities::MINIMIZE
        .union(gdk::ToplevelCapabilities::MAXIMIZE)
        .union(gdk::ToplevelCapabilities::FULLSCREEN);

    #[test]
    fn kyles_layout_puts_all_three_on_the_right() {
        let (left, right) = window_buttons(
            Some("appmenu:minimize,maximize,close"),
            Some(ALL),
            true,
            true,
            false,
        );
        assert!(left.is_empty());
        assert_eq!(
            right,
            vec![
                WindowButton::Minimize,
                WindowButton::Maximize,
                WindowButton::Close
            ]
        );
    }

    #[test]
    fn a_layout_can_put_the_buttons_on_the_left() {
        let (left, right) = window_buttons(Some("close,minimize:"), Some(ALL), true, true, false);
        assert_eq!(left, vec![WindowButton::Close, WindowButton::Minimize]);
        assert!(right.is_empty());
    }

    #[test]
    fn no_colon_applies_the_whole_layout_to_both_sides() {
        let (left, right) = window_buttons(Some("close"), Some(ALL), true, true, false);
        assert_eq!(left, vec![WindowButton::Close]);
        assert_eq!(right, vec![WindowButton::Close]);
    }

    #[test]
    fn an_empty_or_missing_layout_draws_nothing() {
        for layout in [None, Some("")] {
            assert_eq!(
                window_buttons(layout, Some(ALL), true, true, false),
                (Vec::new(), Vec::new())
            );
        }
    }

    #[test]
    fn unknown_tokens_and_the_menus_are_ignored() {
        let (left, right) = window_buttons(
            Some("appmenu,icon,menu,close,spacer:shade,minimize"),
            Some(ALL),
            true,
            true,
            false,
        );
        assert_eq!(left, vec![WindowButton::Close]);
        assert_eq!(right, vec![WindowButton::Minimize]);
    }

    #[test]
    fn capabilities_remove_what_the_compositor_refuses() {
        let only_maximize = gdk::ToplevelCapabilities::MAXIMIZE;
        let (_, right) = window_buttons(
            Some("appmenu:minimize,maximize,close"),
            Some(only_maximize),
            true,
            true,
            false,
        );
        assert_eq!(right, vec![WindowButton::Maximize, WindowButton::Close]);

        let only_minimize = gdk::ToplevelCapabilities::MINIMIZE;
        let (_, right) = window_buttons(
            Some("appmenu:minimize,maximize,close"),
            Some(only_minimize),
            true,
            true,
            false,
        );
        assert_eq!(right, vec![WindowButton::Minimize, WindowButton::Close]);
    }

    #[test]
    fn no_capabilities_at_all_trusts_the_layout() {
        let (_, right) = window_buttons(
            Some("appmenu:minimize,maximize,close"),
            None,
            true,
            true,
            false,
        );
        assert_eq!(
            right,
            vec![
                WindowButton::Minimize,
                WindowButton::Maximize,
                WindowButton::Close
            ]
        );
    }

    #[test]
    fn an_unresizable_or_undeletable_window_drops_the_matching_button() {
        let (_, right) = window_buttons(
            Some("appmenu:minimize,maximize,close"),
            Some(ALL),
            false,
            false,
            false,
        );
        assert_eq!(right, vec![WindowButton::Minimize]);
    }

    #[test]
    fn niri_floats_where_maximize_would_be_and_has_no_minimize() {
        let (_, right) = window_buttons(
            Some("appmenu:minimize,maximize,close"),
            Some(ALL),
            false,
            true,
            true,
        );
        assert_eq!(right, vec![WindowButton::Float, WindowButton::Close]);
    }
}
