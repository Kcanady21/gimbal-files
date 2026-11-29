# P2ba: list view

## What was built

- **One setting.** `[view] mode = "grid" | "list"`, next to `show_hidden`, default
  `"grid"`. `fm_core::config::ViewMode` parses, writes and flips it.
  `Change::SetViewMode` is applied by `ConfigFile::apply` and written by
  `ConfigFile::save`.
- **Two commands.**
  - `view.set-mode` (`mode` choice: grid or list), `Effect::Settings`;
  - `view.toggle-mode` (no arguments), `Effect::Settings`.
  Both map through `change_for`. `view.toggle-mode` is bindable and has the
  readable name "Switch between grid and list" in `hotkeys.rs`'s `NAMES`.
  `view.set-mode` is **not** bindable: its required choice has no editor in the
  P2as shortcut sheet, so the existing catalogue rule
  (`bindable_commands` admits only commands without required arguments,
  `crates/fm-core/src/command/catalogue.rs:897-913`) keeps it out. The brief's
  "both are bindable" cannot hold without an argument editor; the conditional
  wording in the toggle/NAMES paragraphs ("if both are bindable") is what this
  follows. `NAMES` still matches the bindable set exactly.
- **One header toggle**, between the path field and the search pill. It shows
  the other mode: `view-list-symbolic` while in the grid, `view-grid-symbolic`
  while in the list, with the tooltip "List view" / "Grid view". It dispatches
  `view.toggle-mode` as `Caller::Ui`. `Header::refresh_view_mode` is called at
  wire time and after every mode change.
- **One model chain, two presenters.** `FolderView` keeps its `DirectoryList`,
  hidden filter, `SortListModel`, `MultiSelection` and `GridView`, and adds a
  `ColumnView` on the same `MultiSelection`. Each presenter sits in its own
  `GtkScrolledWindow` (both scrollable children of the scroller; a `GtkStack`
  is not scrollable, so one shared scroller would have stopped the grid and
  column view from receiving the adjustment). A `GtkStack` picks the visible
  scroller. The setting only picks the page. New views start from
  `Process::view_mode`; `Process::apply_view_mode` reaches every registered
  view (windows, split tiles and the file chooser) and every header.
- **List columns:** Name (icon + display name, expands), Size, Modified, Type,
  Created.
  - Name icons use the grid's choice: folder SVG, thumbnail, default-app icon
    or placeholder. Thumbnails reuse the grid's thumbnailer and cache at the
    `ICON_ROW` token size.
  - Size: files use `glib::format_size`; folders use the folder-size cache's
    completed total when one exists, otherwise "—". No folder walk is started
    by the list (to avoid walking every folder in a large directory); this is
    the "cached folder size" option in the brief, not the "12 items" one.
  - Modified: `fm_core::properties::date_text`, the Properties dialog's own
    local `%Y-%m-%d %H:%M:%S` formatter.
  - Type: `gio::content_type_get_description`, "Folder" for directories,
    "File" when GIO has no type.
  - Created: `time::created` / `time::created-usec` added to
    `folder/sort.rs`'s attribute list; `properties::date_text`, "—" when the
    filesystem has no creation time.
- **Sorting from headers.** A click on a header dispatches the existing
  `view.set-sort` with the same scope the Settings Sort rows would write
  (folder scope when a per-folder rule exists, otherwise global). Clicking the
  current column flips its order; a new column starts ascending; folders-first
  is preserved. The view also applies the new rule locally, so a headless or
  still-building window is not a special case.
  `SortBy::Created` was added in `fm-core` (parse, string, choice, comparison)
  and in the Settings Sort rows. The header arrow comes from
  `GtkColumnView::sort_by_column`; each column has an inert `CustomSorter` so
  GTK will draw the indicator. `GtkColumnViewSorter`'s `set_column` notifies
  only the new primary column (`gtk-4.22.4:gtk/gtkcolumnviewsorter.c:399`), so
  `sync_sort_indicator` also repaints every title's indicator from the config
  rule (ascending / descending / unsorted). Gimbal's `CustomSorter` remains
  the only rule that sorts the model.
- **List interaction.**
  - Plain, Ctrl and Shift clicks are GTK's row gesture on the shared
    `MultiSelection`; `FolderView` forwards every change to the workspace
    (`Process::selection_drag_tab`), with the changed item moved first so the
    workspace's focused name, status and preview follow the click.
  - Rubber band is `ColumnView::set_enable_rubberband(true)`. GTK applies its
    band to the selection model on drag end
    (`gtk-4.22.4:gtk/gtklistbase.c:1968-1971`), and the same forwarding step
    hands the final set to the workspace. The grid's own band gesture returns
    early in list mode so the two never compete.
  - Up/Down, Shift, Home/End and Page Up/Down go through the existing
    `key_pressed`/`keyboard_move`; list mode uses one column and the realised
    row height. Left/Right stay with GTK in list mode. Enter opens.
  - Double-click activates through `ColumnView::activate`; folders navigate.
  - The item menu and the empty-space menu, rename (anchored on the row's
    cell), drag out and drop in are the grid's existing paths, attached to
    the list cells. The drop-mask uses the realised row rectangles.
  - Hidden files are dimmed by `.gl-list-cell.hidden` from the same
    `HIDDEN_OPACITY` token.
  - Status line, scroll anchor and preview are shared. The anchor is read from
    realised list cells and restored through `ColumnView::scroll_to`.
- **Look.** New rules in `look/css.rs` use the tokens: `.gl-list-cell`
  min-height `DIR_ROW_H`, padding `GAP_M`, icon `ICON_ROW`, name `TEXT_ROW`,
  metadata `TEXT_SMALL`, header padding `GAP_S`; the selected row uses the
  same translucent accent as the grid. The header toggle's class is
  `.gl-icon-button.viewtoggle`, the same 72 px footprint as a nav button with
  its 24 px margin on the left; `header_fits` charges one `nav_button_width`
  for it.
- **File chooser.** No `portal/picker.rs` change was needed: the picker's
  `FolderView` is registered with the same process, so it reads the mode at
  construction and follows changes read-only. It has no toggle, and
  `picker::apply_setting` still keeps sort/hidden local and never writes the
  config.
- **Search results** are untouched.

## Verification

All from the project root with `T="$HOME/.rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin"`:

- `PATH="$T:$PATH" cargo fmt --all --check` — pass.
- `PATH="$T:$PATH" cargo clippy --workspace --all-targets -- -D warnings` —
  pass.
- `PATH="$T:$PATH" cargo test --workspace` — pass:
  - fm-core: 603 passed, 1 ignored; 6 integration passed, 6 ignored; 11
    trash-backend passed, 11 ignored.
  - fm-ui: 585 passed, 14 ignored.
  - fm-agent: 23 passed.
  - fm-cli: 13 passed.
- `PATH="$T:$PATH" cargo build --workspace --release` — pass.
- `PATH="$T:$PATH" cargo deny check` — "advisories ok, bans ok, licenses ok,
  sources ok".
- `scripts/check.sh` — all five steps pass.

The real GTK regression
`folder::view::tests::real_list_view_shows_rows_and_a_size_header_click_writes_the_sort`
runs its inner test in its own process with scratch `XDG_CONFIG_HOME`,
`XDG_STATE_HOME` and `XDG_DATA_HOME` (P2at/P2as shape). It builds a real
`FolderView` in a window over a scratch folder, switches to list view, checks
the realised rows and the visible `list` page, then calls the header click path
on Size: the config becomes Size ascending, the rows sort folders-first by
size, a second click flips to descending and the rows reverse. [observed]

Unit tests cover: mode round-trip, bad value -> grid with one `BadChoice`
problem, `set-mode`/`toggle-mode` -> `Change`, `SortBy::Created` parse/label,
missing creation times last in both orders, Created in a per-folder rule,
`size_text`/`type_text`/`date_text`, the header-click rule, and the new header
width budget.

## API citations

- `gtk4-0.11.5`:
  - `ColumnView::set_enable_rubberband` —
    `src/auto/column_view.rs:213`;
  - `ColumnView::sort_by_column` — `src/auto/column_view.rs:311`;
  - `ColumnView::scroll_to` — `src/auto/column_view.rs:193`;
  - `ColumnView` and `GridView` implement `GtkScrollable`
    (`gtk-4.22.4:gtk/gtkcolumnview.c:302`, `gtk/gtkgridview.c`), which is why
    each has its own `ScrolledWindow`;
  - `ColumnViewColumn::new` takes `impl IsA<ListItemFactory>` —
    `src/auto/column_view_column.rs:24-27`.
- GTK 4.22.4:
  - the header title activates the column's sorter on primary release —
    `gtk/gtkcolumnviewtitle.c:180-190`;
  - the sort indicator is shown for a column that has a sorter, and marks the
    non-primary columns unsorted — `gtk/gtkcolumnviewtitle.c:370-410`;
  - `gtk_column_view_sorter_set_column` notifies only the new column —
    `gtk/gtkcolumnviewsorter.c:367-404`;
  - the row widget is activatable by default — `gtk/gtkcolumnviewrowwidget.c:559`;
  - plain/Ctrl/Shift row selection happens in the list factory widget's click
    gesture — `gtk/gtklistfactorywidget.c:406-470`;
  - rubber-band selection is applied on drag end — `gtk/gtklistbase.c:1968-1971`.
- `gio-0.22.10`: `FileInfo::creation_date_time` exists but I read the raw
  `time::created` attribute because the listing already asks for it —
  `src/auto/file_info.rs:188-196`.
- `fm-core` Properties formatter: `crates/fm-core/src/properties.rs:146-157`.

## What needs a live session

Kyle's main instance was running (`pgrep` found it), so I did not launch the
app. Claude's live checks cover:

1. Header toggle switches every window, tab and split tile, and survives a
   restart; the icon/tooltip show the other mode.
2. All five columns, including folder Size ("—" unless the folder-size
   tooltip has completed a walk) and Created ("—" where the filesystem has no
   value).
3. A real pointer click on each header (the gesture is not synthesized in the
   test), arrow position, Settings Sort rows agreeing, and a per-folder rule.
4. Click/Ctrl/Shift through GTK's row gesture, rubber band, keyboard,
   double-click, rename, both menus, drag out and in.
5. Hidden dimming and preview following the selection.
6. 50% and 100%, light and dark, floating and tiled: row/column readability and
   unclipped headers.
7. The file chooser in list mode with no toggle.

Things to watch specifically:
- GTK's row gesture is the click source in list mode; its Shift range uses
  GTK's own anchor. It should match the grid's `focused` behaviour, but that is
  a live check.
- The column header click is claimed in the capture phase so GTK's own
  header-sort gesture does not fight the config. Columns are not resizable
  (P2ba does not ask for it), so there is no resize edge to lose.
- At narrow widths the non-Name columns keep their natural widths and can
  squeeze the Name column; the window minimum is still the path's, because the
  scroller's horizontal policy is `External`.
- The list icon pixel size is updated in `apply_scale`; app-icon theme changes
  refresh grid cells but list rows only when they are rebound. Worth a live
  check, and a small follow-up if it matters.
- The real test checks that the column view's `GtkScrollable` adjustment is the
  list scroller's and that it has a viewport page size. A long listing's actual
  wheel/trackpad scroll and its restored anchor are live checks.

## Changes outside the brief's Output list

- `crates/fm-ui/src/folder/size.rs`: added `Service::cached_size`, a read-only
  peek at the existing folder-size cache for the Size cell. It never queues a
  scan.
- No `portal/picker.rs` edit was needed (see above).
- `crates/fm-core/src/command/tests.rs` and the catalogue tests were touched
  for the new commands, as the brief's "command tests that list every command"
  allows.

## Claude's review (Nov 29)

Read the notes and the diff. List view is built as asked: the same model chain feeds a
`ColumnView`; one app-wide `[view] mode`; a header toggle; header sorting through the existing
sort rules, plus `SortBy::Created`; and the picker following the mode read-only. Both deviations
are accepted:
- `view.set-mode` isn't bindable, because the shortcut editor has no argument editor;
  `view.toggle-mode` is.
- A folder's Size shows its cached total or "—", so the list never starts a walk of every
  folder.

The header spacing stays even with P2ax: path, 24 px, toggle, 24 px (search's `spaced` margin),
search, 24 px, Trash. No fixes.

**Gates:** `scripts/check.sh` exit 0, 1257 passed, 0 failed, 32 ignored. The real list
regression passed three runs in a row.

**Live run:** `/tmp/gimbal-p2ba/run.sh` (scratch settings and a test folder, then a reopen to
check that the mode persists). It covers the notes' live checks 1–7.

**Kyle's live run (Nov 29):** passed.
