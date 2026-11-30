# P2bb: let the desktop draw the title bar (a Settings choice)

Kyle's choice from Nov 29: a Settings row, **Gimbal's / Desktop's**, offered only where the
compositor can draw a bar. Gimbal's own window and buttons stay the default and the fallback
everywhere.

Gates: `scripts/check.sh` with the 1.95.0 toolchain printed **all checks passed** (fmt, clippy
`-D warnings`, tests, release build, `cargo deny check`). Tests: **1261 passed, 0 failed, 33
ignored** across the workspace (`cargo test --workspace`, 2026-11-29). [observed]

No app was launched. Kyle's `gimbal-files` was not running, but per CLAUDE.md the brief's live
checks are still for Claude. The only real windows were the scratch-XDG ones the real-GTK test
builds and destroys. [observed]

---

## 1. The setting and its command

**Config** (`crates/fm-core/src/config.rs`):

- `[look] title_bar = "gimbal" | "desktop"`, default `"gimbal"`.
- `TitleBarMode` is the typed choice, `parse`/`as_str` included. `Look` carries it beside
  `scale`, `base`, `opacity` and `font`.
- An unknown value logs **one** `BadChoice` at `look.title_bar` and leaves the mode `"gimbal"`.
  A wrong type is one `WrongType` problem and also leaves `"gimbal"`. [observed in
  `config::tests::title_bar_round_trips_and_an_unknown_value_falls_back_to_gimbal`]
- Saving writes only the one key through `toml_edit`, so comments and the rest of the file are
  untouched. [read]

**Commands** (`fm-core/src/command/`):

- `look.set-title-bar title_bar=gimbal|desktop`, `Effect::Settings`, required choice. It has a
  `Change::SetTitleBar` and is **not bindable** because of the required argument, so
  `hotkeys.rs`'s `NAMES` is correctly unchanged.
- `look.reopen-windows`, no arguments, `Effect::Settings`, **UI-only** through
  `UI_ONLY_SETTINGS_COMMANDS`. It writes no config; `app.rs` handles it before `change_for`.
  It is therefore not bindable and is not in `NAMES`. This is the Settings row's Reopen button,
  so it still goes through one named command rather than a private UI path.

## 2. The Settings row

`header.rs`'s Settings popover gains a **Window** heading under View, with:

- **Title bar**
- `✓ Gimbal's` / `   Desktop's`, using the same check-mark rows as the Sort section;
- the note `Changes apply to new windows.`;
- a **Reopen windows** row.

The whole section is built only when
`frame::compositor_draws_title_bars()` is true. On GNOME, X11 or a compositor without the
protocol the row is absent, and every window keeps Gimbal's window and buttons. When the current
window is a Desktop-mode window that GTK still client-decorated, the note says that Gimbal's own
buttons are shown instead.

Clicking a mode dispatches `look.set-title-bar`; the popover then closes as every Settings row
does. `app.rs`'s `after_change` logs the new setting and does not rebuild existing windows.

## 3. Both window paths and the fallback

`frame.rs` holds the decision, next to the window construction that uses it:

- `title_bar_shell(mode, compositor_can_draw) -> TitleBarShell::{Gimbal, Desktop}`. Only
  `desktop` + a compositor that offers KDE's protocol gives `Desktop`; everything else is
  `Gimbal`.
- `window_decoration(mode, compositor_can_draw, gtk_client_decorated) ->
  WindowDecoration::{GimbalButtons, CompositorBar, FallbackButtons}`. `decoration_for_shell`
  is the same decision once the shell is fixed.
- `compositor_draws_title_bars()` asks
  `gdk4_wayland::WaylandDisplay::query_registry("org_kde_kwin_server_decoration_manager")`.
- `gtk_client_decorated(window)` reads GTK's `csd` / `solid-csd` classes.

The test `frame::tests::every_title_bar_combination_names_what_the_window_gets` covers all
eight combinations of (setting, compositor can draw, GTK client-decorated). [observed]

**"Gimbal's"** builds today's `adw::ApplicationWindow` and sets its root with `set_content`. The
header still has P2ax's pinned window buttons; nothing visible changes. [read]

**"Desktop's"** builds a plain `gtk::ApplicationWindow` with no titlebar and sets its root with
`set_child`. GTK then takes its server-decorated path, and Mango's own bar (the one Kyle's B1 work
draws) sits above Gimbal's header. The header keeps tabs, navigation, path, search and Trash;
`win_left`/`win_right` are rebuilt empty and counted as zero in `header_fits`.

**Fallback:** after the window is realised, `WindowUi::shows_gimbal_window_buttons()` reads GTK's
class. If `desktop` was asked for but GTK added `csd`/`solid-csd`, it shows Gimbal's buttons again
and `note_title_bar_fallback()` logs one line:
`desktop was asked for, but GTK marked this window client-decorated; showing Gimbal's own
buttons`. A window can never end up with neither a bar nor buttons. [read]

`WindowUi` stores the setting and the compositor answer it was **built** with, not a live lookup,
so flipping the setting never strips an old window's buttons without giving it Mango's bar.

## 4. GTK's decision and how it is read

- GTK 4.22 has no `xdg-decoration`; it uses KDE's
  `org_kde_kwin_server_decoration_manager` (gtk-4.22.4:gdk/wayland/gdkdisplay-wayland.c:443-469,
  :667). [read]
- `gtk_window_should_use_csd` returns `!gdk_wayland_display_prefers_ssd`
  (gtk-4.22.4:gtk/gtkwindow.c:3979-4000). The display prefers SSD when the manager's default is
  server mode (gdkdisplay-wayland.c:1257-1264). GDK asks for that mode per window in
  `gdk_wayland_toplevel_set_decorated` (gdktoplevel-wayland.c:1434-1455). [read]
- On realise, `gtk_window_realize` calls `gtk_window_enable_csd` and inserts a default
  `GtkHeaderBar` when it decides to keep decorations client-side
  (gtkwindow.c:4494-4507). `gtk_window_enable_csd` adds `csd` on a composited display and
  `solid-csd` otherwise (gtkwindow.c:3147-3162); `gtk_window_set_titlebar(NULL)` removes both
  (:3213-3214). [read]
- **We read those classes directly**; we do not call `gdk_wayland_display_prefers_ssd`, which has
  no Rust binding in `gdk4-wayland-sys` 0.11.5, and there is no `unsafe` in this change. [read]
- `libadwaita` sets a titlebar on every `AdwApplicationWindow`
  (libadwaita-1.9.1:src/adw-application-window.c:280), which is why Gimbal has had no Mango bar
  until now. [read]
- `query_registry` is gdk4-wayland-0.11.5:src/auto/wayland_display.rs:31-38. [read]
- Mango creates the KDE manager and defaults it to server mode
  (`~/mango/src/main.c:753-756`). [read]

On this machine's Wayland display the real-GTK test logged
`built Desktop shell (compositor can draw: true)` and then passed its assertion that the window
has **no** `csd` class. That is the Mango result the brief asks for. [observed]

## 5. Reopen windows

The window type cannot change after construction, so the Settings note says "Changes apply to new
windows" and the **Reopen windows** row dispatches the UI-only `look.reopen-windows`.

`Process::reopen_windows`:

- collects the model windows that have a live `WindowUi` (picker windows are left alone);
- captures each window's current `width()` × `height()`;
- removes and destroys their GTK windows;
- builds them again from the **same workspace model** through `build_window_sized`, which is the
  same `WindowUi::new` path session restore uses, with the captured default size.

Tabs, groups, folders, per-tab selections, back/forward history and scroll anchors all live in
`fm-core::workspace`, which is untouched, so they survive. Search pages are UI state, not workspace
state; a search in progress is closed by `forget_window` and does not come back. There is no
second restore path. [read]

## 6. Look, dialogs, the file chooser and resizing under "Desktop's"

- **Look and transparency:** the plain GTK window still gets the `gimbal-look` class, and the
  stylesheet's window rule selects both `window.gimbal-look` and `window.gimbal-look.background`.
  No CSS rule in `look/css.rs` uses a CSD shadow margin, so nothing had to change. [read]
- **Blur:** `look/blur.rs` was left unchanged. It places the blur region on the window's widget
  rect plus `surface_transform`; with server decorations the transform is zero and the surface is
  the client area, so the region still covers Gimbal's content and stops below Mango's bar.
  [read/inferred; the live check confirms the look]
- **Resize:** under "Desktop's", GTK's CSD resize edges are absent and Mango owns the frame and
  resizing. The header's `WindowHandle` still drags and double-clicks the window, so moving and
  maximizing from Gimbal's header keep working. [read]
- **Dialogs:** `adw::AlertDialog` and `adw::Dialog` are presented with `ui.window()` as before.
  libadwaita's `adw_dialog_present` shows them inside an `AdwWindow`/`AdwApplicationWindow`, but
  when the parent is a plain GTK window it creates a separate GTK dialog window, sets it modal and
  transient for Gimbal's window, and gives it its own client-side decorations
  (libadwaita-1.9.1:src/adw-dialog.c:613-665, :2087-2123). [read]
  Every call site still runs `ui.begin_dialog()` / `end_dialog()`, so `hotkeys_blocked` sees the
  dialog and Gimbal's hotkeys stay blocked while it is open. [read]
  The live check confirms Keyboard Shortcuts, a delete confirmation and a copy conflict.
- **The file chooser:** `portal/picker.rs` reads `process.title_bar_mode()` and the same
  `title_bar_shell` but never writes the config. Under "Desktop's" its window is a plain
  `gtk::ApplicationWindow`, so Mango gives it a bar with Close. Under "Gimbal's", or without the
  protocol, it stays the libadwaita window. [read]

## 7. Files whose stored window type changed

Only these two structs changed their window field from `adw::ApplicationWindow` to the common
`gtk::ApplicationWindow`:

- `crates/fm-ui/src/frame.rs` — `WindowUi.window` and `WindowUi::window()`;
- `crates/fm-ui/src/portal/picker.rs` — `Picker.window`.

`frame.rs` is the only place that needs the adw-specific `set_content`; every other `ui.window()`
call site (`header.rs`, `app.rs`, `fileops/dialogs.rs`, `trash.rs`, `openwith.rs`,
`properties.rs`, `preview.rs`, `hotkeys.rs`) compiled unchanged against `gtk::ApplicationWindow`.
No other `fm-ui` file was changed to fix a type.

`app.rs` gained `title_bar_mode`, `reopen_windows`, `build_window_sized` and the UI-only
`look.reopen-windows` special case. `header.rs` gained the Settings section and the zero-button
branch in `rebuild_window_buttons`. `look/css.rs` and `look/blur.rs` were **not** changed.

## 8. Tests

- `config::tests::title_bar_round_trips_and_an_unknown_value_falls_back_to_gimbal`: round trip,
  save, unknown choice = one `BadChoice` + `"gimbal"`, and both `change_for` choices. [observed]
- `command::tests::reopen_windows_is_ui_only_and_refused_for_every_other_caller`. [observed]
- `frame::tests::every_title_bar_combination_names_what_the_window_gets`: all eight
  combinations. [observed]
- The width budget's zero-button case already lives in
  `look::css::tests::the_window_button_count_comes_from_the_layout`: `header_fits(2000, 0, 0, 1.0)`
  gives back exactly two buttons' width, and the one-button case is checked on either side. With
  Desktop's the header passes zero. [observed]
- `app::tests::real_title_bar_modes_build_the_promised_window`: the outer test spawns the inner
  ignored test in its own process with scratch `XDG_*`. On this display it built:
  - Desktop's → plain GTK, `compositor can draw: true`, no `csd`, no Gimbal buttons;
  - Gimbal's → `adw::ApplicationWindow`, `csd`, Gimbal buttons.
  On a display without the protocol the same test asserts the Gimbal fallback instead. [observed]

## 9. Live checks for Claude

1. Default ("Gimbal's"): looks and works exactly as after P2ax.
2. Settings → Window → "Desktop's", then **Reopen windows**: Mango's bar appears above Gimbal's
   header (Kyle has autohide on), Gimbal's Minimize/Maximize/Close are gone, and Mango's buttons,
   double-click and right-click menu work on Gimbal. Tabs, folders and selection survive.
3. Under "Desktop's": drag Gimbal's header to move the window; resize from Mango's frame; check
   transparency and blur.
4. Under "Desktop's": Keyboard Shortcuts, a delete confirmation and a copy conflict each open above
   Gimbal, are modal, and block Gimbal's hotkeys. They are separate decorated windows now, not
   sheets inside Gimbal's window.
5. File chooser under "Desktop's" (portal switch on) gets Mango's bar with Close.
6. Back to "Gimbal's", Reopen windows: today's look returns.
7. A compositor without the protocol (GNOME/X11, or a Gimbal OS GNOME test): the Window section is
   hidden and Gimbal's own buttons show.

## 10. Outside these files

- No new dependency and no `unsafe`.
- `README.md` and the config documentation do not mention `[look] title_bar` yet; the brief did not
  list them, so they are unchanged. The config parser is the source of truth for now.
- A `window size` is not in the session file (`fm-core/src/workspace` has no window geometry), so
  Reopen windows carries the size in memory rather than through the session format. If Kyle wants
  window sizes restored on launch too, that is a separate workspace/session change.

---

## Claude's review (Nov 29)

**Gates:**
- `scripts/check.sh` passed: 1261 passed, 0 failed and 33 ignored, the same counts as above. **[observed]**
- After my fix, `clippy -D warnings`, `fmt --check` and the debug build pass. **[observed]**

**What I read and agree with:**
- `title_bar_shell` and `window_decoration` cover the whole decision, and the 8-case test matches the brief.
- GTK's choice is read from the `csd`/`solid-csd` classes, with no `unsafe`.
- `rebuild_window_buttons` already reruns on `map`, which comes after realize, where GTK sets `csd`. So the fallback buttons really do appear on a Desktop window that GTK kept client-decorated. The fallback is not only a log line. **[read]**
- Each window stores the mode it was built with, so changing the setting never strips the buttons from a window that is already open.
- Reopen is triggered from an idle callback, so the menu that started it isn't destroyed while its own click handler is still running.
- `reopen_windows` rebuilds through `build_window_sized`, the same path that opens windows on launch. There is no second restore path.
- On Kyle's display, the real-GTK test built a Desktop window without `csd`. **[observed]**

**Fix:**
- `reopen_windows` destroyed windows without stopping the search poll, which `destroy_window` does.
- Destroying a window closes its search (`forget_window`), so the poll could keep running with nothing left to search.
- I added `stop_search_poll_if_idle()` after the destroy loop.

**Left as is:**
- In the fallback case (a compositor that offers the protocol but defaults to client mode), GTK also puts its own default `GtkHeaderBar` on the plain window (gtkwindow.c:4494-4507). That window would show a thin GTK bar above Gimbal's header with Gimbal's buttons. It's ugly but never leaves a window without buttons, and Mango never takes this path. **[inferred]**
- Reopened windows are placed by Mango, so the window's position may change. Its size is kept.
- README and config docs don't mention `[look] title_bar` yet, as the notes say.

**Live run:** `/tmp/gimbal-p2bb/run.sh`.
- Part 1 covers live checks 1–4 and 6 on Mango.
- Part 2 runs Gimbal with `GDK_BACKEND=x11` to stand in for a compositor without the protocol (check 7).
- Brief check 5, the file chooser, waits for a release, because the portal launches the installed Gimbal.

**Kyle's live run (Nov 29):** passed, with one spacing fix asked for. When the desktop draws the bar, the Search → Trash gap should be the same as the List → Search gap.

- **Cause:** the search pill's right margin and Trash's left margin both added a full `gl` gap, so that gap was twice the List → Search one. **[read]**
- **Fix (Claude):** new rule `.gl-trash.last { margin-left: 0; margin-right: {gl}px; }` in `look/css.rs`. `rebuild_window_buttons` sets the `last` class whenever no window button follows Trash: under Desktop's, or when the layout puts every button on the left. The gap moves from Trash's left side to its right, so the header's total width and `header_fits` are unchanged. A stylesheet test covers the rule at 100% and 50%. **[observed]**
- **Gates:** `scripts/check.sh` passed, with 1261 passed, 0 failed and 33 ignored. **[observed]**
- **Live check:** `/tmp/gimbal-p2bb-gap/run.sh`.

## Follow-up (Nov 30): ask to reopen after a title-bar change

Kyle's request: the Settings menu closes on a choice, so applying a new title bar meant opening
Settings again for the **Reopen windows** row. Now choosing Gimbal's or Desktop's asks right
away (Claude, `header.rs` only):

- After `look.set-title-bar`, the row reads the saved setting back (an unwritable `config.toml`
  leaves it unchanged) and compares it with this window's bar (`window_shell_mode`: an
  `AdwApplicationWindow` is Gimbal's bar, because the section only exists where the compositor
  can draw one). If they differ (`reopen_applies_change`), a popover asks: "Reopen windows now to
  apply the new title bar?" with "Tabs and window sizes are kept.", plus **Later** and **Reopen
  now**.
- Reopen now has focus, so Enter reopens. Later, Escape and a click outside leave the windows as
  they are. Reopen dispatches `look.reopen-windows` from an idle, the same way the row does, so
  the click returns before its window is rebuilt.
- Choosing the bar the window already has, including switching back after Later, asks nothing.
- The popover hangs off the window's content box, not `window.child()`, for the reason P2bi's
  re-check found (`fileops::dialogs::prompt_anchor`: `AdwDialogHost` stretches popovers). It
  blocks hotkeys while open (`begin_dialog` / `end_dialog`).
- The Settings note and the Reopen windows row stay, for after a Later.

Tests: `reopening_is_offered_only_when_the_saved_bar_differs_from_the_window`,
`the_reopen_question_names_what_it_applies_and_what_is_kept`. Gates [observed]: 1356 passed, 0
failed, 41 ignored.
