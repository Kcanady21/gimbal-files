# P2bo: pane title bars in the split view

Brief: `../gimbal-files-prompts/phase2/P2bo-pane-title-bars.md` (Kyle, Dec 10, 2026: "the same
attached header layout for splitview as Gimbal Text does"). Built by Claude on Kyle's word
("Build P2bo"), on top of main at c6db906 (0.2.2). It ports Gimbal Text's M2c3 (`7e1f637`) pane
bar, with M2u's (`f7ed9d8`) slimmer ✕.

## What changed

- **[read] One frame per tile.** A split tile is now one `gl-tile` frame holding, top to bottom,
  a title bar (`gl-tile-bar`, a `gtk::CenterBox`), a `LINE_THIN` rule (`gl-tile-bar-rule`) and
  the folder grid. The floating tile pill, its `pill_wrap` scroller and the `CONTROL_H + GAP_S`
  band above each frame are gone.
- **[read] The bar.** The folder name is centred and ellipsizes; the ✕ (`gl-tile-close`) sits at
  the right. The name, the bar's accessible label and its tooltip (the full folder path) follow
  navigation inside the tile (`sync_folder`). The ✕'s tooltip and accessible label are
  "Close Tab".
- **[read] Sizes** (`look/tokens.rs`): new `ICON_PANE_CLOSE = 20` and
  `tile_bar_height(scale)`: the larger of one `TEXT_ROW` line (Pango's 1.40 em) and the ✕, plus
  `GAP_S / 2` above and below. **36 px at 100 %**, 18 at 50 %, 72 at 200 %. Files has no
  interface-text-size setting, so Text's `ui_text_size` factor is left out.
- **[read] The look** (`look/css.rs`): Text's bar rules. A focused tile's bar is tinted
  `alpha(@accent_bg_color, 0.35)`; others are transparent over the frame. Files' inset focus ring
  on `.gl-tile.focused` is unchanged. An administrator tile's bar is `@error_bg_color` with
  `@error_fg_color` text and ✕, and its rule is red too. The frame already gets `.admin` from
  `FolderView::refresh_admin_scope` (`folder/view.rs`), which walks up to the `gl-tile` ancestor,
  so no code change was needed there.
- **[read] What the bar does** (`attach_handlers`):
  - left-click focuses the tile (the tile's capture-phase click still gives the grid focus);
  - **middle-click closes the tab** (new: the pill had none; Text's bar does), through the same
    `tab.close` dispatch as the ✕ (`close_tab`);
  - right-click opens the tile menu, anchored on the bar, with the old drag/`menu_blocked` guards;
  - the ✕ closes the tab;
  - file drops and spring-loading (`dnd::attach_folder_target`, `dnd::spring_load`) moved from
    the pill to the bar;
  - a drag on the bar moves the tile: `pill_at` became `bar_at`, which hits the bar's full width.
- **[read] Tooltips hide during a tile drag** (`set_bar_tooltips(false)` in `start_tile_drag`,
  back on in `finish_tile_drag` and the tile branch of `cancel_drag`). `gtk_widget_set_tooltip_text`
  turns `has-tooltip` back on (`gtkwidget.c:10175`), so `sync_folder` hides it again if a folder
  changes mid-drag.
- **[read] Stuck bars** (`stuck_geometry`, Text's M2c3 rule): when a tile's top scrolls above the
  view, the frame's top edge and bar hold the view's top and the frame's bottom keeps moving.
  Once only `min_frame_height` is left, the whole tile scrolls off. `content_offset` is how far
  the frame top moved down its slot; the grid moves up by the same, so its bottom stays put.
  The grid's `Fixed` plane now clips (`Overflow::Hidden`), so a shifted grid never draws over the
  bar.
- **[read] Minimum tile height**: `tile_chrome` (bar + rule + the frame's two borders = 42 px)
  plus one grid row: `min_slot_height(1.0)` = **186** (was 202: pill 50 + gap 8 + row 144).
  `min_frame_height` is the same value. `grid_size` is the slot minus `tile_chrome`.
- **[read] Border grabbing**: the stacked-tile border strip is now the gap only, down to the lower
  frame's top (which follows a stuck frame). Before, it also took the pill band beside the pill.
  A bar is never a border.
- **[observed] Each tile gains 20 px** at 100 %: the 58 px pill band is replaced by 38 px (bar +
  rule) inside the frame.

## Removed pill paths

`pill_is_wide`, `pill_label_chars`, `pill_overhead`, `pill_char_width`, `pill_width`,
`frame_rect`, `PillLayout`, `pill_layout`, `dragged_pill_layout`, `pill_content_rect`,
`pill_zone`, `press_on_pill` (test-only), `pill_at` (now `bar_at`), `Stuck::pill_y` and
`stuck_geometry`'s `frame`/`pill_h` arguments, `Tile::pill` / `pill_wrap`, `TileParts::pill` /
`pill_wrap`, the `wide` class and the label width cap in `place_all`, the pill wrap's
`insert_after` raising in `apply_parts`, the `active` class on the pill, and the CSS rules
`.gl-pill.tile` and `.gl-pill.tile.wide`. The `.gl-pill` rules stay: the header uses them.
`PILL_W` stays in the token table (`tokens_lost_nothing_in_the_merge` checks it).

## Sources and GTK APIs

- **[read]** `gtk4-0.11.5:src/auto/center_box.rs:110,121` — `set_center_widget`,
  `set_end_widget`; `gtk-4.22.4:gtk/gtkcenterbox.c:410,444`. `gtkcenterlayout.c:146-196`: with
  `shrink-center-last` (default TRUE) the centre label shrinks first and the end ✕ keeps at least
  its minimum, so a long name ellipsizes rather than covering the ✕.
- **[read]** `gtk4-0.11.5:src/auto/widget.rs:1246` (`set_has_tooltip`), `:1412`
  (`set_tooltip_text`), `:1346` (`set_overflow`).
- **[read]** The geometry and bar are adapted from Gimbal Text `crates/gt-ui/src/split.rs`
  (`make_tile`) and `split/geometry.rs` (`stuck_geometry`), which were themselves adapted from
  this file at `7a56702`. Same author and licence; no new code from elsewhere.
- No `unsafe`, no new dependency.

## Verification

- **[observed]** `scripts/check.sh` passed three times (twice in a row on the change, once more
  after removing a temporary size log used in the live run): fmt, Clippy `-D warnings`, the
  workspace tests on a private Broadway display (`headless.sh: private Broadway`, no
  `gtk4-broadwayd` left afterwards), the release build and `cargo deny check`
  (`all checks passed`).
- **[observed]** New tests: `the_tile_bar_is_one_row_with_half_gaps` (36/18/72 px, never as tall
  as the old band), `the_tile_title_bar_replaces_the_tile_pill` (bar, focus tint, ✕, rule, admin
  bar, no `.gl-pill.tile`, 50 % sizes), `bar_hit_test` (full width, not the grid or the gutter),
  `border_hit_test_covers_the_gap_but_not_the_bar`, `a_stuck_tiles_strip_follows_its_frame_top`,
  `the_minimum_tile_is_the_bar_the_rule_and_one_grid_row`,
  `a_visible_slot_leaves_its_bar_at_the_slot_top`,
  `a_slot_top_above_the_view_sticks_the_frame_top_and_bar`,
  `the_frame_shrinks_to_its_minimum_then_scrolls_off`, `a_pinned_column_never_moves_its_bars`.
  The pill-layout tests they replace are gone; the layout, drop and border tests that used the
  pill band now use `tile_chrome`.

### Live run

**[observed]** Release build on a private `gtk4-broadwayd :47` with a private `dbus-daemon`,
scratch `XDG_CONFIG_HOME`/`XDG_STATE_HOME`/`XDG_DATA_HOME`/`XDG_CACHE_HOME` under
`/tmp/gimbal-p2bo-live`, and a five-tile session (`[[Alpha, Beta, Gamma], [Delta, long name]]`)
over scratch folders. Everything was stopped by PID.

```text
split: tile bar 36 px; pill band removed: +20 px per tile
split: layout ... bars [(TabId(2), Rect { x: 40, y: 0, w: 291, h: 36 }), ...]
split: layout ... bars [(TabId(2), Rect { x: 40, y: 110, ...   (left column scrolled: Alpha's bar stuck)
split: 3 dropped at Swap(TabId(5))                              (Beta's bar dragged onto Delta)
split: border press at (342, 628) hit Some(Columns)
split: resizing the column border from x 342                    (share 500 -> 321)
```

Seen in the browser:
- each tile is one outlined frame with its bar inside the top edge, the name centred, the ✕ at
  the right and the rule under it; the focused tile's bar is tinted;
- scrolling the split: the left column scrolled and the right one stayed pinned; Alpha's bar held
  the top while its frame shortened, and its grid stayed clipped under the rule;
- dragging Beta's bar onto Delta swapped them, and Beta took focus;
- right-click on a bar opened the tile menu (Close, Open in New Window, Open in Own Tab, Close
  Group) under the bar;
- hovering a bar showed the full folder path;
- dragging the column border resized both columns' bars; a 97 px tile shows "…" and the ✕.

Two Broadway problems, both outside this change:
- **The long-named tile's ✕ drew as an empty circle under Broadway.** A temporary log showed every
  ✕ allocated 16×16 with its 16×16 icon. Unchanged 0.2.2 under Broadway draws its long-named
  *pill* ✕ the same empty way. On a private headless Mango (`~/mango/build-local/mango`,
  `WLR_BACKENDS=headless`, empty config, screenshot with `grim`), every ✕ drew correctly,
  including that tile's.
- **`gtk4-broadwayd` aborted once** (`broadway-output.c:458: assertion failed:
  (!reused_node->consumed)`) while a bar tooltip was showing, which ended that app run. The
  second run didn't hit it.

**[observed] One GTK warning at maximize is pre-existing:** `Allocation height too small. Tried to
allocate 686x861, but GtkFixed ... needs at least 686x1209`. Unchanged 0.2.2 (built from
`git archive c6db906` in `/tmp/gimbal-p2bo-base`) logs the identical line with the identical sizes
at the same moment.

## Needs a hand test (Kyle's desktop)

- **[inferred] Dropping files on a bar** (copy/move into that tile's folder) and **spring-loading**
  (hold a drag over a bar). Broadway has no drag and drop: `gdk/broadway/gdkdnd-broadway.c:85`
  only creates an empty drag.
- **[inferred] Middle-click on a bar closes that tab.** The browser pane's tools have no middle
  button.
- **[inferred] The look on Kyle's theme:** the focused bar's tint against the frame, an
  administrator tile's red bar, and the bar at 50 % and 200 % scale (Ctrl+scroll).
- **[inferred] A tile drag:** the bar tooltip hides as the drag starts and returns after the drop
  or Escape.
- **[inferred] Scrolling a tall split** with a mouse wheel over the gaps: stuck bars and the stacked
  border strip (now only the gap) are still easy to grab.

## Outside the brief

- Nothing. Only `split.rs`, `look/css.rs`, `look/tokens.rs` and this file changed;
  `folder/view.rs` needed no change.
- Not done, by the brief: Text's Pane Gap setting (`split_gap`). Files keeps `GAP_L` between tiles
  and `GAP_2XL` at the sides.

## Released

**[observed]** Released as **Gimbal Files 0.3.0** on Dec 10, 2026 together with the other split
brief (P2bo + P2bp): tag `v0.3.0` at 85d36a8 (`scripts/check.sh` passed on it, 1436 tests),
gimbal-nix main = stable = f810947 ("What's new" section added), and Kyle's whole system built
from it without switching. Not on any ISO; the binary cache isn't refreshed (signing key
missing). The hand-test list above is still open.
