# P2bp: any number of split columns, sideways scrolling and an adjustable pane gap

Brief: `../gimbal-files-prompts/phase2/P2bp-split-columns.md` (Kyle, Dec 10, 2026: Gimbal Text's
multi-column split and horizontal scrolling, then "I do want the adjustable gap between panes").
Built by Claude on Kyle's word ("Build P2bp"), on top of P2bo (378d07c). Ported from Gimbal Text
at 65131ff (its M2c1, M2c2 and M2c3), whose rules began as this repo's own two-column code.

## What changed

### The model (fm-core)
- **[read] `workspace/split.rs` is Text's n-column rules file**, with an origin line:
  `Columns = Vec<Vec<TabId>>`, `Width::{Default, Hand}`, `Drop::NewColumn { at }`,
  `add_to_shorter`, `initial_columns` (a single tab is now one one-tile column, not `[[t], []]`),
  `columns_without` (empty columns removed, two-column floor, rebalance), `apply_drop`,
  `add_column_plan` / `add_column`, `move_to_column`, `move_within_column`, `neighbour`,
  `reading_order`, `push_size`, `heights_after_change`, `heights_after_close`,
  `widths_after_change`. Text's tests came with it (they include every old Files rule test).
- **[read] `SplitLayout { columns, heights: Vec<Heights>, widths: Vec<Width> }`**;
  `width_permille` and `DEFAULT_WIDTH_PERMILLE` are gone. New `SplitLayout::with_columns` /
  `single`.
- **[read] New workspace operations**: `set_column_widths` (replaces `set_width_share`; one entry
  per column, a hand width 0–`MAX_HAND_WIDTH` = 100 000), `split_add_column`, `split_move_tile`,
  `split_focus`, `split_focus_reading`. Add Column with every column holding one tile makes a
  **new tab at home** (Text's "Untitled"), which takes the focus. A tile drop now focuses the
  dropped tile, as in Text.
- **[read]** Closing, moving a tab to another group, and adding one (`add_tile`, Text's rule: a
  single tab and the new one become a two-column split) keep heights and widths in step with the
  columns. `check_invariants` checks one height and one width per column, two or more columns
  for two or more tabs, and no damaged hand width.

### Sessions
- **[read]** Written: `columns` (any number), `heights` and **`widths`** (`"default"` or design
  px, Text's format). `width_permille` is no longer written.
- **[read] A 0.2.2 session loads as before**, with default widths: its `width_permille` share is
  dropped once, with no problem reported. Its single-tab `[[0], []]` columns load as one column.
- **[read] Repairs**: a heights/widths list longer or shorter than the columns is cut or padded
  with defaults, silently. A hand width outside 0–100 000 is a `RestoreProblem::Width` and
  becomes the default (replaces `WidthShare`).
- **[read] If Kyle goes back to 0.2.2**: its `read_columns` reads only the first two columns
  (`take(2)`), so a three-or-more-column session doesn't hold every tab, `columns_match` fails,
  and 0.2.2 reports one "columns did not match its tabs" problem and lays the group out as its
  two balanced columns. Nothing is lost; the extra `widths` key is ignored.

### Commands, shortcuts and the gap setting
- **[read] New commands** (`Effect::View`, the same caller rules as `group.split`):
  `split.add-column`, `split.move-tile-left/-right/-up/-down`, `split.focus-left/-right/-up/-down`,
  `split.focus-previous/-next`. Text's `split.show-in-new-tile` is left out, per the brief.
- **[read] Default keys, as Text's after M4a**: Ctrl+Alt+Page Up / Page Down focus the previous /
  next tile; Ctrl+Alt+Shift+arrows move the tile. **No default** for `split.focus-left/right/
  up/down` (Gimbal OS's Mango binds Ctrl+Alt+arrows to resize a window:
  `gimbal-nix/desktop/mango/default-shortcuts.conf:138-141`) or `split.add-column`. The new keys
  are free in Files' table and in Mango's binds (Mango binds Ctrl+Shift+arrows and Ctrl+Alt+arrows,
  not the three-modifier form).
- **[read] The shortcut editor** (P2as) lists all 14 new commands with plain names
  (`hotkeys.rs` `NAMES`; its test requires a name for every bindable command).
- **[read] `[view] split_gap`**, design px, default **16**, 0–48, step 4 (Text's constants). A
  value out of range, fractional or not a number is a config problem, and the `[view]` section
  falls back to its defaults, as for its other keys. `view.split-gap-larger/smaller/reset`
  (`Effect::Settings`, the caller rules of `view.zoom-in`, no default keys); a step past either
  end is no change. Saves are one-key writes like every config change.

### The split view (fm-ui)
- **[read] Widths**: Text's `Board::new` rule (`column_widths`): hand widths are kept but never
  below `TILE_MIN_W`; default columns share what's left, never below it. Past that, the body is
  wider than the view and the split scrolls sideways (`ScrolledWindow` horizontal policy
  `Automatic`, the `Fixed` sized to `body_size`).
- **[observed] `TILE_MIN_W` = 504 design px, three grid cells.** The brief asked for about four
  cells at "roughly 420–460". Measured in the live run: a tile's grid viewport is its width minus
  **148 px** (a 392 px tile gave `viewport 244 px`, a 577 px tile `429`, a 504 px tile `356`),
  because the grid keeps its 72 px `GRID_MARGIN` sides inside a tile. Three cells need 355 px of
  viewport (3 × 97 + 2 × 32), so 503 px of tile. Four cells would need 632 px, too wide for two
  columns next to the preview panel. **[inferred]** On Kyle's 2560 px screen with both side
  panels (his screenshot: about 1230 px for the split), two columns fit and a third scrolls.
- **[read] The pane gap** sets the gutter between columns, the gap between stacked tiles and the
  left/right/bottom margin (`frame(…, gap)`); it replaces 0.2.2's fixed `GAP_L` gutter (24) and
  `GAP_2XL` margin (40). At 0 the tiles get Text's `join-left/right/top/bottom` classes (one
  shared line, square meeting corners), and both border kinds keep a `GAP_S`-wide grab band
  centred on the shared line. Changing the gap relays out with the 200 ms motion and keeps hand
  widths and heights.
- **[read] Drops**: a gutter, the left margin and anything right of the last column is
  `NewColumn`, drawn as a vertical line down the visible height; inside a column the old insert
  bands and swaps are unchanged. A new-column preview keeps the other tiles in place (the column
  count changes only on drop).
- **[read] Column-border drags** (`Border::Width(column)`): Text's M2c2 rule. The drag captures
  every drawn width in design px; the column left of the border grows or shrinks (never below
  `TILE_MIN_W`) and the columns after it move along; written once as all-hand widths when the
  drag ends. A double-click on a column border resets **every** width to `Default`.
- **[read] Edge scrolling**: a tile drag held within 80 design px of any edge of the visible
  area scrolls that way, up to 24 px per 16 ms tick. Escape, a second button or an invalid drop
  restore the layout **and the scroll position** the drag started from.
- **[read] Scrolling the focused tile into view** on both axes (200 ms) when the focus moves to it
  or a column comes or goes. It clamps to the body size it computes and, when GTK hasn't grown the
  scroll range yet (right after Add Column), waits once for the adjustment's `upper` to change.
- **[read] Add Column button**: Text's strip right of the scroller (`gl-icon-button
  gl-split-add`, `list-add-symbolic`, "Add Column"), so it never covers a tile.
- **[read] Menus**: a tile bar's menu has Close, Open in New Window, Open in Own Tab, Move Left,
  Move Right ("Move to New Column" in the last column), Move Up, Move Down, Add Column, Close
  Group; moves that can't apply are dimmed (decided with the same fm-core functions). A split
  group's header pill menu has Add Column. Settings ▸ View has a **Pane gap** row: −, the value
  ("16 px", click to reset), +; the menu stays open and every window's row follows a change.
- **[read] Log**: one line per distinct layout, e.g.
  `split: 3 columns, widths [504, 589, 504], gap 16 px, body 1661 of 1203, scroll x=458`.

## Sources and APIs
- **[read]** Ported from Gimbal Text 65131ff: `crates/gt-core/src/workspace/split.rs` (whole
  file), `workspace/mod.rs` (`add_tile`, `add_column`, `move_tile`, `focus_dir`,
  `focus_reading`, close sizing), `session.rs` (`read_widths`), `crates/gt-ui/src/split.rs` (the
  Add Column strip), `split/geometry.rs` (`Board::new` widths, `drop_at` new-column bands,
  `border_at` 0 px bands) and `look/css.rs` (join classes). Same author and licence.
- **[read]** `gtk-4.22.4:gtk/gtkviewport.c:521-548`: the viewport's scroll range is the child's
  minimum (scroll policy MINIMUM), so `gtk_widget_set_size_request` on the `Fixed`
  (`gtk4-0.11.5:src/auto/widget.rs:1382`) sets both scroll ranges.
- **[read]** `gtk4-0.11.5:src/auto/scrolled_window.rs:310` (`set_policy`),
  `src/auto/adjustment.rs:190,242` (`upper`, `set_value`), `connect_notify_local(Some("upper"))`
  for the one-shot wait; `libadwaita-0.9.2:src/auto/timed_animation.rs:25` and
  `src/auto/animation.rs:127` (`skip` a running scroll before a new one).
- No `unsafe`, no new dependency.

## Verification
- **[observed]** `scripts/check.sh` passed (fmt, Clippy `-D warnings`, 1436 tests on a private
  Broadway, release build, `cargo deny`) before the live run, twice in a row; after the live-run
  fixes (the measured `TILE_MIN_W`, the scroll-into-view wait) it passed twice more in a row,
  1436 tests each, `headless.sh: private Broadway` both times and no `gtk4-broadwayd` left.
- **[observed] New tests**: fm-core — Text's n-column rule tests; the 14 new commands in the
  catalogue; `split_gap` read/range/fallback and stepping/saving; add-column (take, new home tab,
  refused on a single tab without using an id), moves, focus by direction and reading order,
  `NewColumn` drop focus, close removing a column; sessions round-tripping 2, 3 and 5 columns,
  a 0.2.2 session, padded/cut lists, out-of-range widths. fm-ui — width sharing and the minimum
  with sideways scrolling, border drags pushing later columns, five columns pinned
  independently, the gap at 0/16/48 (gutter, margin, stacked gap), both grab bands at 0, every
  column border, `NewColumn` hits at the left margin/gutter/right edge and its vertical line,
  the join and Add Column CSS, the token, and the model→rects conversion with hand widths.
- **[observed] A real bug found by a test**: `border_at` skipped a column's stacked borders when
  its right neighbour was empty; fixed.

### Live run
Release build on a private `gtk4-broadwayd :47` and private `dbus-daemon`, scratch
`XDG_CONFIG_HOME`/`XDG_STATE_HOME`/`XDG_DATA_HOME`/`XDG_CACHE_HOME` under `/tmp/gimbal-p2bp-live`,
a **0.2.2-format session** (two columns, `width_permille = 700`) over scratch folders, a
1700 × 1000 browser view with the preview panel hidden. Everything stopped by PID; no
`gtk4-broadwayd` left.

```text
session: restored 1 window(s)                                   (0.2.2 session, no problem)
split: 2 columns, widths [577, 578], gap 16 px, body 1203 of 1203, scroll x=0
command: split.add-column via Ui (view)
split: 3 columns, widths [504, 504, 504], gap 16 px, body 1576 of 1203, scroll x=0
split: scroll to tile 5: x 0 -> 373, y 0 -> 0                   (the new column comes into view)
split: border press at (1049, 542) hit Some(Width(1))
split: border drag dx 85 widths [504, 589, 504]                 (column 1 grows, column 2 pushed)
split: 3 columns, widths [504, 589, 504], gap 16 px, body 1661 of 1203, scroll x=373
(restart) split: 3 columns, widths [504, 589, 504] ...          (hand widths restored)
split: 3 columns, widths [504, 589, 504], gap 48 px, body 1789 of 1203
split: 3 columns, widths [504, 589, 504], gap 0 px, body 1597 of 1203
command: split.move-tile-left via Ui (view)
split: 2 columns, widths [577, 578], gap 16 px, body 1203 of 1203   (a column removed, widths reset)
split: scroll to tile 5: x 458 -> 0, y 0 -> 0
command: split.move-tile-right via Ui (view)                    ("Move to New Column")
split: 3 columns, widths [504, 504, 504], gap 16 px, body 1576 of 1203, scroll x=0
split: scroll to tile 5: x 0 -> 373, y 0 -> 0
split: tile drag cancelled; sliding everything back             (Escape mid-drag)
```

Seen in the browser:
- the 0.2.2 session came up as two columns; after one save the file has
  `widths = ["default", "default"]` and no `width_permille`;
- Add Column made a third column at the minimum width, the body scrolled sideways (scrollbar at
  the bottom) and Delta, moved to the new column, was scrolled into view;
- a 504 px tile shows three grid cells per row;
- the Settings ▸ View **Pane gap** row stepped 16 → 48 with the menu open, refused a step past
  48, reset to 16 from the value, and stepped to 0, where the tiles touch with one shared line;
  `split_gap` was saved each time;
- the tile menu dims moves that can't apply (a lone tile in the last column: Move to New Column,
  Move Up, Move Down) and its Move Left / Move to New Column work;
- dragging a tile from near the left edge scrolled the body left (edge scrolling) and the drop
  then swapped it with the tile under the pointer, keeping the hand widths.

Found and fixed during the live run:
- **`TILE_MIN_W` was first 392** (from the CSS alone); the live grid showed two cells per row,
  which led to the 148 px measurement and 504.
- **The new column wasn't scrolled into view**: the scroll ran before GTK had grown the scroll
  range, so every animation frame clamped to 0 (a temporary log showed `upper 1203` at the
  scroll, `upper 1576` 500 ms later). It now waits for `upper` once.

Broadway problems, outside Gimbal Files (both also seen in P2bo):
- `gtk4-broadwayd` aborted several times with `broadway-output.c:458: assertion failed:
  (!reused_node->consumed)`, ending that run; each was restarted from the saved session.
- Long drags sometimes lost their release, leaving a tile lifted (Escape cancelled it cleanly),
  and Ctrl+Alt+Page Up never reached the app from the browser.

## Needs a hand test (Kyle's desktop)
- **[inferred] Dropping a tile into a gutter or past the last column** (new column) with a real
  mouse: Broadway lost the release of the long drags tried. The rule and its vertical line are
  unit-tested; Move to New Column worked live.
- **[inferred] Ctrl+Alt+Page Up / Page Down** (focus previous / next, scrolling off-screen tiles
  into view) and **Ctrl+Alt+Shift+arrows** (move the tile). Unit-tested in fm-core; the browser
  didn't deliver the keys.
- **[inferred] Shift+wheel and touchpad sideways swipes** over the split; dragging a column
  border at Pane gap 0 (unit-tested); a tile drag held at the left and right edges.
- **[inferred] The look on Kyle's theme**: the + strip, the joined lines at gap 0, the default
  16 px gap (0.2.2 had 24 between tiles and 40 at the sides), and whether 504 px (three cells)
  is the right minimum on his screen with both side panels open.

## Outside the brief's file list
- `crates/fm-ui/src/hotkeys.rs`: plain names for the 14 new bindable commands (its test requires
  them).
- `crates/fm-ui/src/frame.rs` (`WindowUi::apply_split_gap`) and `content.rs`
  (`Content::set_split_gap`): the path from a gap change to each window's split view.
- `crates/fm-core/src/command/tests.rs`: the catalogue order test.
- `set_column_heights` stays; `set_width_share` became `set_column_widths` (the brief suggested
  one setter for both; two kept the change small).

## Released

**[observed]** Released as **Gimbal Files 0.3.0** on Dec 10, 2026 together with the other split
brief (P2bo + P2bp): tag `v0.3.0` at 85d36a8 (`scripts/check.sh` passed on it, 1436 tests),
gimbal-nix main = stable = f810947 ("What's new" section added), and Kyle's whole system built
from it without switching. Not on any ISO; the binary cache isn't refreshed (signing key
missing). The hand-test list above is still open.
