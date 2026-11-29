# P2ax: header and sidebar tweaks

Five changes Kyle asked for on Nov 25 (window buttons reworked Nov 29), each with its own
section and live check. No new dependency, no `unsafe`, no new colours. All citations are
`crate-version:path:line` from the pinned sources unless they are GTK's own C source under
`../gimbal-refs/`.

Gates: `scripts/check.sh` with the 1.95.0 toolchain printed **all checks passed**
(fmt, clippy `-D warnings`, tests, release build, `cargo deny check`). Tests: **1200 passed,
0 failed, 31 ignored** across the workspace; `fm-ui` alone **570 passed, 13 ignored**
(`cargo test --workspace`, 2026-11-29). [observed]

Nothing launched: Kyle's `gimbal-files` was running (`pgrep -a gimbal-files` →
PID 2677947), so per CLAUDE.md the app was not started and the live checks below are for
Claude. [observed]

The existing real-GTK header regression,
`app::tests::real_header_enter_shows_file_and_folder_rows_in_the_list_store`, passed in the
suite. It builds a real `WindowUi` (so `Header::wire`, the map rebuild and the settings
notify path all ran against a real window), presents it, and drives the header entry
through its own signal — no pointer or keyboard injection. [observed]

---

## 1. The "N tabs" pill: hover highlights, a click opens

**What changed** (`header.rs`):

- **Removed the hover-open.** `make_accordion` no longer installs an
  `EventControllerMotion`; its `connect_enter` handler used to call `open_accordion`
  (old `header.rs:1114-1130`). Nothing else went with it: there was **no close-on-leave
  handler and no hover timer** in this file or in `popup.rs`, so there was nothing more to
  delete. The click gesture (`GestureClick`, button 1) still opens the list.
- **The pill is now focusable and opens from the keyboard.** Before this brief the pill
  itself had no key controller — the only key controller was on the open list's scroller
  (`accordion_key`). With hover removed, Tab could not reach the pill at all, so it now
  sets `set_can_focus(true)` and a capture-phase `EventControllerKey` opens it on
  Return, KP_Enter or Space (`header.rs:1315-1337`). This is the "keyboard opener" the
  brief asks to keep; it is new code because the old opener did not exist. [read]
- **Hover colour** (`look/css.rs:143`):

  ```
  .gl-pill.accordion:hover { background-color: {HOVER}; }
  ```

  The accordion pill now has its own `accordion` class (`header.rs:1259-1261`) so the
  ordinary tab pills are untouched. The rule uses the same `HOVER` token as
  `.gl-section-pill:hover` (`look/css.rs:167`) and inherits `.gl-pill`'s existing
  `transition: background-color {hover_ms}ms` (`look/css.rs:140`). A matching
  `:focus-visible` ring uses the existing `FOCUS_RING` token (`look/css.rs:144`), like the
  section pills' rule.

**Live check (Claude):** hover the "N tabs" pill — the background changes and no list
opens. Click opens it. Tab to the pill and press Enter/Space — it opens and the active row
takes focus.

---

## 2. The window buttons follow the desktop

### The decision (pure, tested)

`platform::window_buttons(layout, caps, resizable, deletable, niri) -> (Vec<WindowButton>,
Vec<WindowButton>)` (`platform.rs:79-138`). [read]

- The layout is `GtkSettings::gtk-decoration-layout`; split once at `:` (left, right).
  With no colon the whole string applies to **both** sides, exactly as
  `get_layout` does (gtk-4.22.4:gtk/gtkwindowcontrols.c:127-161). A missing or empty
  layout draws no buttons, as GTK does (:133-138). GTK's own default is
  `menu:minimize,maximize,close` (gtk-4.22.4:gtk/gtksettings.c:854-856).
- Only `minimize`, `maximize`, `close` are drawn. `appmenu`, `menu`, `icon` and unknown
  tokens are ignored. GTK does not trim whitespace inside the list and neither do we.
- Filters: `close` needs `deletable`; `maximize` needs `resizable` — GTK's rules
  (:307-469, with `window_notify_cb` redrawing on `deletable`/`resizable`/`maximized`,
  :429-441).
- **Capabilities on top of GTK's rules** (GTK never consults them: no occurrence of
  "capabilit" in `gtkwindowcontrols.c` [observed]): drop Minimize without
  `ToplevelCapabilities::MINIMIZE` and Maximize without `MAXIMIZE`
  (gdk4-0.11.5:src/auto/flags.rs:835-843, `Toplevel::capabilities`
  gdk4-0.11.5:src/auto/toplevel.rs:84).
- **No capabilities at all:** `caps = None` (no surface yet) and
  `Some(ToplevelCapabilities::empty())` are both treated as "trust the layout". GDK's
  toplevel starts with no capabilities and fills them from the compositor's first
  `xdg_toplevel` configure, so an empty set means "nothing learned yet", not "refused".
  [inferred from the GDK Wayland backend's configure-driven property; the live check on
  Mango will confirm the buttons do not disappear on the first frame]
- **niri:** the `maximize` token becomes `WindowButton::Float` and Minimize is dropped
  regardless of capabilities, because niri has no xdg maximize for Gimbal to toggle. The
  non-niri action for `maximize` is a real maximize/restore.

`controls_here()` is still the one place that decides niri versus the rest
(`platform.rs:45-51`); the layout and capability filter sit on top of it. Its obsolete
`minimize` field was removed — the layout now owns that decision — which also removes the
dead-code warnings the old struct would have produced.

### The widgets (`header.rs`)

- Two groups, `win_left` before ☰ and `win_right` after Trash
  (`header.rs:331`, `:405`), rebuilt by `rebuild_window_buttons` (`:665-698`).
  Appending in layout order keeps the Tab chain in visual order.
- Minimize uses the existing symbolic `window-minimize-symbolic`; Close uses
  `MockupIcon::Close`; the niri Float uses `MockupIcon::Float` with the float palette.
- Maximize uses a **new glyph**, `MockupIcon::Maximize`
  (`crates/fm-ui/icons/gimbal-maximize-symbolic.svg`), drawn from `float.svg`'s front
  window so the stroke weight and corner radius match. **Restore reuses
  `MockupIcon::Float`** (the two-window mark) — no second new glyph is needed.
- Live updates:
  - `notify::gtk-decoration-layout` on `gtk::Settings::default()`
    (gtk4-0.11.5:src/auto/settings.rs:165-172, `connect_gtk_decoration_layout_notify`
    :1000) rebuilds both groups.
  - `connect_map` rebuilds with the surface present and installs one
    `notify::capabilities` watch on the `gdk::Toplevel`
    (gdk4-0.11.5:src/auto/toplevel.rs:299).
  - `notify::resizable`/`notify::deletable` rebuild.
  - `notify::maximized` only swaps the Maximize/Restore glyph in place
    (`sync_maximize_glyph`, `header.rs:791-808`), so the clicked button is never destroyed
    inside its own handler.

### Width budget

`look/css.rs`:

- `header_fits(available, pills, window_buttons, scale)` now takes the **actual number of
  buttons drawn** (`css.rs:399-417`), left and right together, each charged
  `window_button_width` (`css.rs:385-387`).
- `update_layout` passes `self.win_button_total` and no longer adds a separate Minimize
  term (`header.rs:927-943`). With Kyle's layout that is three buttons; with the old
  two-button run it is two, so the old expectations are unchanged at two.
- Left-side buttons mirror the right side's spacing:
  `.gl-icon-button.winbtn.left { margin-left: 0; margin-right: {gl}px; }`
  (`css.rs:120`), and `.gl-icon-button.maximize image { -gtk-icon-size: {ismall}px; }`
  (`css.rs:123`) gives the new glyph the same size as Float/Close.

New/changed tests: `platform::tests` covers Kyle's layout, `close,minimize:` (all left),
a no-colon layout, an empty/missing layout, unknown tokens, each missing capability, no
capabilities at all, unresizable/undeletable, and niri. `look/css.rs` gained
`the_window_button_count_comes_from_the_layout` (2 vs 3 vs 0 vs 1 buttons); existing
`header_fits` expectations were updated only by passing the new `2` argument, and are
otherwise unchanged.

**Live check (Claude):** with `appmenu:minimize,maximize,close` the header ends
Minimize, Maximize, Close. Each works; Maximize becomes Restore and back; a minimized
window returns from the dock. Then:

```
gsettings set org.gnome.desktop.wm.preferences button-layout 'close:'
```

and the buttons become one Close at the left, at once, no restart; restore Kyle's value
afterwards. Worth noting on Mango whether the three buttons appear immediately at map or
only after the first configure (both are handled).

---

## 3. Search moves right of the address bar, left of Trash

`Header::new`'s row order is now (`header.rs:331-405`):

menu, back, forward, up, tab strip, new tab, path field, **search box**, Trash, window
buttons (and the left window-button group before menu when the layout asks for it).

The search box is still the icon button plus the crossfading revealer (`P1l`); only its
position in the row changed (`row.append(&search_box)` moved after the path field,
`header.rs:394`). When the field opens it takes its width from the hexpanding path field,
so Trash and the window buttons stay on screen; `update_layout`'s `searching` term still
subtracts the same field width (`header.rs:930-934`). The results page and every search
behaviour are unchanged, and Ctrl+F still opens the field.

The row is a plain `GtkBox`, not a list, so there is no pure "row order" function to unit
test; the Tab chain follows the children automatically.

**Live check (Claude):** the search button sits between the path field and Trash; Ctrl+F
opens the field there, the path field gives up width, and nothing is pushed off the
header.

---

## 4. Free space on hover over the drive bars

- `free_space_text(total, free)` (`sidebar.rs:1476-1483`) formats both values with
  `glib::format_size`, so it matches the capacity label beside the bar. GLib separates
  value and unit with U+00A0 (no-break space), so the test literals use `\u{a0}`.
- `DriveRow::paint` sets the tooltip on `self.bar` on every repaint (`sidebar.rs:1663-1672`),
  so a capacity refresh updates the text. `self.bar` contains the overlay with the
  "% Full" label and the capacity label, so the whole bar row is one hover target.
- **The bar's tooltip wins over the row's.** `build_internal_row` still sets
  `row.root.set_tooltip_text(...)` (`sidebar.rs:810`); GTK queries the innermost widget
  with a tooltip first, so the bar answers inside the bar and the row answers everywhere
  else on the row. Nothing had to be duplicated or removed.
- `total == 0` clears the tooltip rather than saying "0 bytes free of 0 bytes".

Test: `sidebar::tests::the_drive_tooltip_shows_free_of_total` — 123.4/964.2 GB,
500.0 MB/1.0 GB, and the zero case. [observed via the test's expected strings, which match
GLib 2.84's output checked with PyGObject]

**Live check (Claude):** hover the Main Drive bar and an Internal Drives bar — "123.4 GB
free of 964.2 GB"; hover the row's name — the row's usual tooltip still shows.

---

## 5. The ☰ button opens Settings directly

- `menu_button` now calls `open_settings_menu` (`header.rs:2134-2141`).
- The Settings popover's first rows are **New Window**, then **Quit**, then a
  `GtkSeparator`, then the "Settings" heading (`header.rs:2308-2325`). Both use the
  existing `menu_item` helper and the same `window.new` / `app.quit` commands as the old
  main menu.
- `open_main_menu` was removed; nothing else called it. `Header::open_settings` (the
  `app.settings` command's entry point) still opens the same popover.
- P2aw's cap still applies: `crate::popup::capped_scroller` keeps the popover scrolling
  inside the window when it is taller than the space below ☰ (`header.rs:2903-2915`),
  and `show_named("settings", …)` still closes a stale Gimbal popover first.

**Live check (Claude):** one click on ☰ opens Settings; New Window and Quit are the top
two rows above the separator, and both work.

---

## API citations

- `gtk-decoration-layout` getter and notify: gtk4-0.11.5:src/auto/settings.rs:165-172,
  :1000-1020; `gtk::Settings::default()` is the display's settings object.
- GTK's controls (layout split, filters, notify list): gtk-4.22.4:gtk/gtkwindowcontrols.c
  :127-161, :307-469, :429-441.
- Capabilities: gdk4-0.11.5:src/auto/toplevel.rs:84, :299;
  src/auto/flags.rs:835-843 (MAXIMIZE, MINIMIZE).
- `GtkWindow` maximize state: gtk4-0.11.5:src/auto/window.rs:744, :1666.
- `GtkWindow` surface: gtk4-0.11.5:src/auto/native.rs:56.
- Mockup SVG painting and palettes: `look/icons.rs` header comment, unchanged.

## Needs a live session

1. Accordion pill: hover changes colour and opens nothing; click and keyboard open.
2. Window buttons under Kyle's layout, including the live `gsettings` layout change, the
   Maximize/Restore swap and a minimize round trip. Also note whether the buttons appear
   before the first configure on Mango.
3. Search position and the path field giving up width.
4. Drive-bar free-space tooltip (Main and Internal), row tooltip elsewhere.
5. ☰ opens Settings in one click with New Window/Quit at the top.

## Outside these files / notes for the reviewer

- No file outside the Output list was touched. The portal picker's own header
  (`portal/picker.rs:601`) keeps its old search position; it is a different window type and
  not part of this brief.
- `portal::tests::real_save_dialog_answers_names_paths_and_collisions` failed twice during
  the first full `cargo test` (the child's Name entry read "c.odt" instead of
  "Untitled.odt") and then passed standalone and in both later full runs, including
  `scripts/check.sh`. It is a process-spawning GTK regression that does not touch the
  header; treating it as a flake, but Claude may want to re-run it once more. [observed]
## Claude's review (Nov 29)

Read the notes and the diff. All five sections are as briefed.
- `window_buttons` follows GTK's own layout rules, including the no-colon "both sides" case
  and an empty layout drawing nothing, and adds the capability filter GTK lacks.
- Maximize swaps its glyph in place rather than rebuilding the button inside its own click.
- The accordion's new keyboard opener fills a gap the hover-open used to hide.
- The drive tooltip relies on GTK asking the innermost widget first, which is right.
No fixes needed.

**Gates in isolation:** this tree also holds P2ay's archive work, which was started at 08:55 in
the same folder (`crates/fm-core/src/archive/`, `Cargo.toml`, `Cargo.lock`,
`fm-core/src/lib.rs`). So P2ax was checked in a separate git worktree at `HEAD` holding only
P2ax's seven files, with its own `CARGO_TARGET_DIR`. `scripts/check.sh` exit 0: 1200 passed,
0 failed, 31 ignored, matching the agent's counts.

**The flaky save-dialog test:** the agent's first run saw the Name entry read "c.odt". That's
the known effect (P2at review) of a real test window on Kyle's desktop getting a real keystroke.
It's not a code fault, and it passed in both later runs and in the worktree.

**Live run:** `/tmp/gimbal-p2ax/run.sh` builds from the worktree. It covers all five checks,
including a 15 s switch of the desktop layout to `'close:'`, with a trap that always puts Kyle's
layout back.

**Kyle's live run (Nov 29):** everything worked, with two points, both fixed in review:

1. **The search button's gap.** After moving next to the path field it sat flush against it:
   `.gl-search` had only a right margin, and its old left gap came from the Up button's nav
   margin. It now gets a 24 px left gap like the new-tab button's on the other side, through a
   `spaced` class (`.gl-search.spaced { margin-left: GAP_L }`). The main header always adds it.
   The file chooser adds it only in Open, where search follows the path field directly; in Save
   the New Folder button sits between them and already has its own margin. `header_fits` counts
   the extra `GAP_L`, and every fixed width in the CSS tests moved by exactly that gap. At scale
   1 the two-pill collapse boundary is now 1620 px (was 1596); at 0.5 it's 810.
2. **Window buttons scrolled off in a narrow window.** The whole row, buttons included, lived in
   the horizontal `External` scroller. The buttons now sit outside it:
   `WindowHandle > outer[gl-header] > [win_left][scroller > row][win_right]`. `outer` carries
   the height and side insets, and the row has no padding. The scroller's page size (`available`)
   no longer includes the insets or the buttons, so `update_layout` adds them back before calling
   `header_fits`, and the budget's meaning and tests are unchanged. Letting the compositor draw
   the bar instead isn't available to a GTK 4 window on Wayland (no `xdg-decoration` support), so
   pinning is the way to keep them visible.

**Gates after the fixes (worktree):** `scripts/check.sh` exit 0, 1200 passed, 0 failed, 31
ignored.
