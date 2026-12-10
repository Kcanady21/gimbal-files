// SPDX-License-Identifier: GPL-3.0-or-later
//! The split view: one tile per tab in two columns.
//!
//! The column rules (which tab sits where, the rebalance, the drops) live in
//! `fm-core` (P2d). This module is the pixel side, ported from the spike's
//! `look-body/split.rs` after P1m-r9: the frame, the slot layout, the pinned
//! short column, the stuck tile, the drop hit test and line, the border hit
//! test, and the drag preview. Every tile owns one P2i folder view, kept for
//! as long as the tile is shown.
//!
//! Each tile is one outlined frame with its title bar inside its top edge,
//! a rule, then the grid (P2bo, Gimbal Text's M2c3/M2u pane bar). The bar is
//! part of the frame, so a slide always moves both together.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use fm_core::config::{SortBy, SortOrder, SortRule};
use fm_core::workspace::{
    Columns, Drop, FocusDir, Group, Heights, SplitLayout, TabId, Width, Window, WindowId,
    apply_drop, heights_after_change,
};
use gtk::gdk;
use gtk::glib;
use gtk::pango;

use crate::app::Process;
use crate::dnd;
use crate::folder::FolderView;
use crate::look::motion;
use crate::look::tokens::*;

// ---------------------------------------------------------------------------
// Pure pixel rules
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// The split view's margins and the space its columns share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The pane gap from the sides and the bottom; the top is flush.
    pub inset: i32,
    /// The pane gap between columns and between stacked tiles.
    pub gutter: i32,
    pub inner_w: i32,
    pub inner_h: i32,
}

/// The frame for a view at `scale` with a pane gap of `gap` design px (P2bp:
/// Gimbal Text's `split_gap`, one value for the gutter and the margin; it
/// replaces 0.2.2's fixed `GAP_L` gutter and `GAP_2XL` margin).
pub fn frame(view_w: i32, view_h: i32, scale: f64, gap: u32) -> Frame {
    let gap = scaled(f64::from(gap), scale);
    Frame {
        inset: gap,
        gutter: gap,
        inner_w: (view_w - 2 * gap).max(1),
        inner_h: (view_h - gap).max(1),
    }
}

/// The viewport size, scale and pane gap the layout is computed for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub w: i32,
    pub h: i32,
    pub scale: f64,
    /// The pane gap in design px.
    pub gap: u32,
}

impl Viewport {
    pub fn frame(self) -> Frame {
        frame(self.w, self.h, self.scale, self.gap)
    }

    /// The pane gap in drawn px.
    pub fn gap_px(self) -> i32 {
        scaled(f64::from(self.gap), self.scale)
    }
}

/// The parts of a group's `SplitLayout` the split draws.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutState {
    pub columns: Columns,
    pub heights: Vec<Heights>,
    pub widths: Vec<Width>,
}

impl LayoutState {
    pub fn from_layout(layout: &SplitLayout) -> Self {
        Self {
            columns: layout.columns.clone(),
            heights: layout.heights.clone(),
            widths: layout.widths.clone(),
        }
    }
}

/// The narrowest a column may be, by layout or by a border drag:
/// `TILE_MIN_W` (P2bp, three grid cells). Past it the split scrolls sideways.
pub fn min_column_width(scale: f64) -> i32 {
    scaled(TILE_MIN_W, scale)
}

/// The part of a tile that isn't grid: its title bar, the rule under it and
/// the frame's top and bottom borders.
pub fn tile_chrome(scale: f64) -> i32 {
    tile_bar_height(scale) + 3 * scaled(LINE_THIN, scale)
}

/// The shortest a tile's slot may be dragged: its title bar, the rule, the
/// frame's borders and one grid row of content (P2bo; was the pill band plus
/// one row).
pub fn min_slot_height(scale: f64) -> i32 {
    tile_chrome(scale) + scaled(CELL_H, scale)
}

/// The half-visible-height floor that a default layout applies beyond four
/// tiles, else 0.
pub fn half_floor(total: usize, f: &Frame) -> i32 {
    if total > 4 {
        ((f.inner_h - f.gutter) / 2).max(1)
    } else {
        0
    }
}

/// Equal heights for `n` slots in design pixels.
pub fn default_heights(n: usize, inner_h: i32, gap: i32, floor: i32, scale: f64) -> Vec<i32> {
    if n == 0 {
        return vec![];
    }
    let avail = (inner_h - (n as i32 - 1) * gap).max(1);
    let each = (avail / n as i32).max(1).max(floor);
    vec![(each as f64 / scale).round().max(1.0) as i32; n]
}

/// The heights a column's slots remember, before the last tile's fill.
pub fn stored_heights(
    heights: &Heights,
    n: usize,
    inner_h: i32,
    gap: i32,
    floor: i32,
    scale: f64,
) -> Vec<i32> {
    let default = default_heights(n, inner_h, gap, floor, scale);
    match heights {
        Heights::Default => default,
        Heights::Hand(v) => (0..n)
            .map(|row| v.get(row).copied().unwrap_or(default[row]))
            .collect(),
    }
}

/// The heights actually drawn for a column ending above the visible height.
pub fn fill_last(heights: &[i32], visible: i32, gap: i32) -> Vec<i32> {
    let n = heights.len();
    if n == 0 {
        return vec![];
    }
    let mut out = heights.to_vec();
    let used: i32 = out.iter().sum::<i32>() + (n as i32 - 1) * gap;
    if used < visible
        && let Some(last) = out.last_mut()
    {
        *last += visible - used;
    }
    out
}

/// The result of dragging a stacked border: remembered and drawn heights.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pushed {
    pub stored: Vec<i32>,
    pub shown: Vec<i32>,
}

/// Push the border at `border` (1..n) down by `dy` unscaled design pixels.
pub fn heights_after_push(
    heights: &[i32],
    border: usize,
    dy: i32,
    min_h: i32,
    visible: i32,
    gap: i32,
) -> Pushed {
    let mut stored = heights.to_vec();
    if stored.len() >= 2 && border > 0 && border < stored.len() {
        stored[border - 1] = (stored[border - 1] + dy).max(min_h.max(1));
    }
    let shown = fill_last(&stored, visible, gap);
    Pushed { stored, shown }
}

// From gimbal-text 65131ff: crates/gt-ui/src/split/geometry.rs (`Board::new`).
/// Every column's drawn width, left first. A hand width is kept but never
/// below the minimum; `Default` columns share what is left equally, never
/// below the minimum, the rightmost taking any odd pixels. When the columns
/// don't fit, the body is wider than the view and scrolls sideways.
pub fn column_widths(f: &Frame, widths: &[Width], count: usize, scale: f64) -> Vec<i32> {
    let minimum = min_column_width(scale);
    let mut out: Vec<Option<i32>> = (0..count)
        .map(|column| match widths.get(column) {
            Some(Width::Hand(width)) => Some(scaled(f64::from(*width), scale).max(minimum)),
            _ => None,
        })
        .collect();
    let defaults = out.iter().filter(|width| width.is_none()).count() as i32;
    if defaults > 0 {
        let available = f.inner_w
            - count.saturating_sub(1) as i32 * f.gutter
            - out.iter().flatten().sum::<i32>();
        let available = available.max(defaults * minimum);
        let each = available / defaults;
        let mut remainder = available % defaults;
        for width in out.iter_mut().rev().filter(|width| width.is_none()) {
            let extra = i32::from(remainder > 0);
            *width = Some(each + extra);
            remainder -= extra;
        }
    }
    out.into_iter()
        .map(|width| width.unwrap_or(minimum))
        .collect()
}

/// The widths after the border on the right of `column` moves `dx` design
/// px: that column grows or shrinks (never below `min_w`) and the columns
/// after it move along; every other width stays. `shown` holds the drawn
/// widths in design px when the drag started.
pub fn widths_after_drag(shown: &[i32], column: usize, dx: i32, min_w: i32) -> Vec<i32> {
    let mut out = shown.to_vec();
    if let Some(width) = out.get_mut(column) {
        *width = fm_core::workspace::push_size(*width, dx, min_w.max(1));
    }
    out
}

/// The slot rects of every column, left first, top to bottom.
pub fn layout(state: &LayoutState, view: Viewport) -> Vec<Vec<Rect>> {
    let columns = &state.columns;
    let total: usize = columns.iter().map(Vec::len).sum();
    if total == 0 || view.w <= 0 || view.h <= 0 {
        return vec![Vec::new(); columns.len()];
    }
    let scale = view.scale;
    let f = view.frame();
    let widths = column_widths(&f, &state.widths, columns.len(), scale);
    let gap = f.gutter;
    let half = half_floor(total, &f);
    let chrome = tile_chrome(scale);
    let mut x = f.inset;
    columns
        .iter()
        .enumerate()
        .map(|(column, tiles)| {
            let n = tiles.len();
            let w = widths[column];
            let column_x = x;
            x += w + gap;
            if n == 0 {
                return Vec::new();
            }
            let heights = state.heights.get(column).cloned().unwrap_or_default();
            let mut shown: Vec<i32> = match &heights {
                Heights::Default => {
                    let avail = (f.inner_h - (n as i32 - 1) * gap).max(1);
                    vec![(avail / n as i32).max(chrome + 1).max(half); n]
                }
                Heights::Hand(v) => {
                    let default = default_heights(n, f.inner_h, gap, half, scale);
                    (0..n)
                        .map(|row| {
                            let design = v.get(row).copied().unwrap_or(default[row]);
                            scaled(design as f64, scale).max(chrome + 1).max(1)
                        })
                        .collect()
                }
            };
            let used: i32 = shown.iter().sum::<i32>() + (n as i32 - 1) * gap;
            if used < f.inner_h
                && let Some(last) = shown.last_mut()
            {
                *last += f.inner_h - used;
            }
            let mut y = 0;
            let mut out = Vec::with_capacity(n);
            for h in shown {
                out.push(Rect {
                    x: column_x,
                    y,
                    w,
                    h,
                });
                y += h + gap;
            }
            out
        })
        .collect()
}

/// The body's content size: wide enough for every column plus the margins
/// (at least the view), tall enough for the tallest column plus the bottom
/// margin (at least the view).
pub fn body_size(slots: &[Vec<Rect>], view: Viewport) -> (i32, i32) {
    let f = view.frame();
    let right = slots.iter().flatten().map(|r| r.x + r.w).max().unwrap_or(0);
    let bottom = slots.iter().flatten().map(|r| r.y + r.h).max().unwrap_or(0);
    (
        (right + f.inset).max(view.w),
        (bottom + f.inset).max(view.h),
    )
}

/// Whether one column's tiles fit inside the visible height.
pub fn column_fits(slots: &[Rect], view: Viewport) -> bool {
    let f = view.frame();
    slots
        .last()
        .map(|last| last.y + last.h <= f.inner_h + 1)
        .unwrap_or(true)
}

/// Each column's y offset for a scroll value: a fitting column stays pinned.
pub fn column_offsets(slots: &[Vec<Rect>], view: Viewport, scroll: i32) -> Vec<i32> {
    let scroll = scroll.max(0);
    slots
        .iter()
        .map(|column| if column_fits(column, view) { scroll } else { 0 })
        .collect()
}

/// Move each column's slots by its scroll offset, in place.
pub fn offset_slots(slots: &mut [Vec<Rect>], view: Viewport, scroll: i32) {
    let offsets = column_offsets(slots, view, scroll);
    for (column, column_slots) in slots.iter_mut().enumerate() {
        for slot in column_slots {
            slot.y += offsets[column];
        }
    }
}

/// The grid scroller's size inside a tile: the frame's content box under the
/// title bar and its rule.
pub fn grid_size(slot: Rect, scale: f64) -> (i32, i32) {
    let thin = scaled(LINE_THIN, scale);
    (
        (slot.w - 2 * thin).max(1),
        (slot.h - tile_chrome(scale)).max(1),
    )
}

/// The shortest a stuck tile's frame may stay visible: the same as the
/// shortest slot, so its bar, its rule and one grid row.
pub fn min_frame_height(scale: f64) -> i32 {
    min_slot_height(scale)
}

/// A tile's stuck geometry, in content coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stuck {
    /// The visible frame: the bar sits at its top.
    pub frame: Rect,
    /// How far the frame's top moved down its slot; the grid moves up by
    /// the same amount so its bottom stays put.
    pub content_offset: i32,
}

/// Gimbal Text's M2c3 rule: when a tile's top scrolls above the view, its
/// frame's top edge and title bar hold the view's top while its bottom keeps
/// moving; once only `minimum` is left, the whole tile scrolls off.
pub fn stuck_geometry(slot: Rect, scroll: i32, visible_h: i32, minimum: i32) -> Stuck {
    let not_stuck = Stuck {
        frame: slot,
        content_offset: 0,
    };
    if slot.y >= scroll || slot.y - scroll >= visible_h {
        return not_stuck;
    }
    let bottom = slot.y + slot.h;
    let minimum = minimum.clamp(0, slot.h.max(0));
    let top = if bottom - scroll < minimum {
        bottom - minimum
    } else {
        scroll
    };
    Stuck {
        frame: Rect {
            x: slot.x,
            y: top,
            w: slot.w,
            h: bottom - top,
        },
        content_offset: top - slot.y,
    }
}

/// How far a tile's frame (and its bar) sits below its slot's top: 0 unless
/// the tile is stuck.
pub fn frame_top(slot: Rect, scroll: i32, visible_h: i32, scale: f64) -> i32 {
    stuck_geometry(slot, scroll, visible_h, min_frame_height(scale)).content_offset
}

/// A tile's title bar in content coordinates, at its stuck position: the
/// slot's full width, `tile_bar_height` tall.
pub fn bar_rect(slot: Rect, scroll: i32, visible_h: i32, scale: f64) -> Rect {
    Rect {
        x: slot.x,
        y: slot.y + frame_top(slot, scroll, visible_h, scale),
        w: slot.w,
        h: tile_bar_height(scale),
    }
}

/// The rect of every tile in `order`, from its column and row.
pub fn rects_by_tile(order: &[TabId], columns: &Columns, slots: &[Vec<Rect>]) -> Vec<Rect> {
    let mut out = vec![
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
        order.len()
    ];
    for (column, tiles) in columns.iter().enumerate() {
        for (row, tile) in tiles.iter().enumerate() {
            if let Some(slot) = slots.get(column).and_then(|s| s.get(row))
                && let Some(index) = order.iter().position(|id| id == tile)
            {
                out[index] = *slot;
            }
        }
    }
    out
}

/// The per-column slot rects of a committed layout, from rects in `order`.
pub fn slots_of(columns: &Columns, order: &[TabId], rects: &[Rect]) -> Vec<Vec<Rect>> {
    columns
        .iter()
        .map(|tiles| {
            tiles
                .iter()
                .filter_map(|tile| {
                    order
                        .iter()
                        .position(|id| id == tile)
                        .and_then(|index| rects.get(index).copied())
                })
                .collect()
        })
        .collect()
}

/// A column's left and right edges.
fn column_span(slots: &[Rect]) -> Option<(i32, i32)> {
    let first = slots.first()?;
    Some((first.x, first.x + first.w))
}

/// The drop under the pointer. Between columns, left of the first and right
/// of the last is a new column (P2bp, Gimbal Text's M2c2); inside a column,
/// the gap band wins over the tile under it.
pub fn drop_at(
    columns: &Columns,
    order: &[TabId],
    rects: &[Rect],
    from: TabId,
    px: i32,
    py: i32,
    gap: i32,
) -> Option<Drop> {
    let slots = slots_of(columns, order, rects);
    let spans: Vec<(i32, i32)> = slots.iter().filter_map(|s| column_span(s)).collect();
    if spans.len() != slots.len() || spans.is_empty() {
        return None;
    }
    if px < spans[0].0 {
        return Some(Drop::NewColumn { at: 0 });
    }
    for column in 1..spans.len() {
        if px >= spans[column - 1].1 && px < spans[column].0 {
            return Some(Drop::NewColumn { at: column });
        }
    }
    if px >= spans[spans.len() - 1].1 {
        return Some(Drop::NewColumn { at: spans.len() });
    }
    for (column, s) in slots.iter().enumerate() {
        let n = s.len();
        let (x, right) = spans[column];
        if px < x || px >= right {
            continue;
        }
        for row in 1..=n {
            let (centre, band) = if row < n {
                (s[row].y - gap / 2, s[row - 1].h / 5)
            } else {
                let last = s[n - 1];
                (last.y + last.h, last.h / 5)
            };
            let band = band.max(1);
            if py >= centre - band && py <= centre + band {
                return Some(Drop::Insert { column, row });
            }
        }
        for (row, tile) in columns[column].iter().enumerate() {
            if *tile != from && s[row].contains(px, py) {
                return Some(Drop::Swap(*tile));
            }
        }
    }
    None
}

/// The drop line's rect: across the target column at the gap for an insert,
/// or down the visible height at the new column's place for `NewColumn`.
pub fn drop_line(slots: &[Vec<Rect>], drop: Drop, view: Viewport, scroll: i32) -> Option<Rect> {
    let gap = view.gap_px();
    let thin = scaled(LINE_THIN, view.scale).max(1);
    match drop {
        Drop::Insert { column, row } => {
            let s = slots.get(column)?;
            let n = s.len();
            if n == 0 {
                return None;
            }
            let y = if row < n {
                s[row].y - gap / 2
            } else {
                s[n - 1].y + s[n - 1].h + gap / 2
            };
            Some(Rect {
                x: s[0].x,
                y: y - thin / 2,
                w: s[0].w,
                h: thin,
            })
        }
        Drop::NewColumn { at } => {
            let spans: Vec<(i32, i32)> = slots.iter().filter_map(|s| column_span(s)).collect();
            let left = match at.checked_sub(1) {
                Some(before) => spans.get(before)?.1,
                None => spans.first()?.0 - gap,
            };
            let right = spans.get(at).map_or(left + gap, |span| span.0);
            Some(Rect {
                x: (left + right - thin) / 2,
                y: scroll.max(0),
                w: thin,
                h: view.frame().inner_h,
            })
        }
        Drop::Swap(_) => None,
    }
}

/// A border under the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Border {
    /// The border on the right of `column`, between it and the next.
    Width(usize),
    Heights {
        column: usize,
        row: usize,
    },
}

/// The border under the pointer: the whole gutter between two columns, or the
/// gap between two stacked tiles down to the lower frame's top (which follows
/// that frame when it is stuck). At a 0 px gap there is no gutter, so a
/// `GAP_S`-wide band centred on the shared line keeps both kinds draggable
/// (Gimbal Text's M2c3). A bar is never a border.
pub fn border_at(
    slots: &[Vec<Rect>],
    x: i32,
    y: i32,
    scroll: i32,
    view: Viewport,
) -> Option<Border> {
    let scale = view.scale;
    let gap = view.gap_px();
    let grab = scaled(GAP_S, scale);
    let minimum = min_frame_height(scale);
    for (column, s) in slots.iter().enumerate() {
        let Some((left, right)) = column_span(s) else {
            continue;
        };
        if let Some(next) = slots.get(column + 1)
            && let Some((next_left, _)) = column_span(next)
        {
            let bottom = s
                .iter()
                .chain(next.iter())
                .map(|r| r.y + r.h)
                .max()
                .unwrap_or(0);
            let top = s.iter().chain(next.iter()).map(|r| r.y).min().unwrap_or(0);
            let in_gutter = if gap == 0 {
                x >= right - grab / 2 && x < right + grab / 2
            } else {
                x >= right && x < next_left
            };
            if in_gutter && y >= top.max(0) && y <= bottom {
                return Some(Border::Width(column));
            }
        }
        if x < left || x >= right {
            continue;
        }
        for row in 1..s.len() {
            let edge = s[row - 1].y + s[row - 1].h;
            let next_frame_top = stuck_geometry(s[row], scroll, view.h, minimum).frame.y;
            let hit = if gap == 0 {
                y >= edge - grab / 2 && y < edge + grab / 2 && y < next_frame_top + grab / 2
            } else {
                y >= edge && y < next_frame_top
            };
            if hit {
                return Some(Border::Heights { column, row });
            }
        }
    }
    None
}

/// The layout, viewport and scroll a live drag preview needs.
pub struct Board<'a> {
    pub layout: &'a LayoutState,
    pub view: Viewport,
    pub scroll: i32,
}

/// The live drag layout: the drop under the pointer and every tile's rect.
/// A drop that would change the column count keeps the current columns in
/// the preview (the other tiles stay put) and shows the drop line instead.
pub fn drag_layout(
    board: &Board<'_>,
    order: &[TabId],
    rects: &[Rect],
    from: usize,
    px: i32,
    py: i32,
    grab: (i32, i32),
) -> (Option<Drop>, Vec<Rect>) {
    let mut out = rects.to_vec();
    let Some(&rect) = rects.get(from) else {
        return (None, out);
    };
    let Some(&from_id) = order.get(from) else {
        return (None, out);
    };
    let mut target = drop_at(
        &board.layout.columns,
        order,
        rects,
        from_id,
        px,
        py,
        board.view.gap_px(),
    );
    if let Some(drop) = target {
        match apply_drop(&board.layout.columns, from_id, drop) {
            Some(next) if next.len() == board.layout.columns.len() => {
                let next_state = LayoutState {
                    heights: heights_after_change(
                        &board.layout.columns,
                        &board.layout.heights,
                        &next,
                    ),
                    widths: board.layout.widths.clone(),
                    columns: next,
                };
                let mut slots = layout(&next_state, board.view);
                offset_slots(&mut slots, board.view, board.scroll);
                for (column, tiles) in next_state.columns.iter().enumerate() {
                    for (row, tile) in tiles.iter().enumerate() {
                        if let (Some(slot), Some(index)) = (
                            slots[column].get(row),
                            order.iter().position(|id| id == tile),
                        ) {
                            out[index] = *slot;
                        }
                    }
                }
            }
            Some(_) => {}
            None => target = None,
        }
    }
    out[from] = Rect {
        x: px - grab.0,
        y: py - grab.1,
        w: rect.w,
        h: rect.h,
    };
    (target, out)
}

/// The title-bar hit test: which tile's drawn bar holds the point.
pub fn bar_at(
    order: &[TabId],
    rects: &[Rect],
    x: i32,
    y: i32,
    scroll: i32,
    visible_h: i32,
    scale: f64,
) -> Option<TabId> {
    rects
        .iter()
        .position(|r| bar_rect(*r, scroll, visible_h, scale).contains(x, y))
        .and_then(|index| order.get(index).copied())
}

/// Which tile a click at (x, y) in content coordinates focuses.
#[cfg(test)]
pub fn tile_at(order: &[TabId], rects: &[Rect], x: i32, y: i32) -> Option<TabId> {
    rects
        .iter()
        .position(|r| r.contains(x, y))
        .and_then(|index| order.get(index).copied())
}

// ---------------------------------------------------------------------------
// The widgets
// ---------------------------------------------------------------------------

struct Slot {
    pos: Rc<Cell<(f64, f64)>>,
    size: Rc<Cell<(i32, i32)>>,
    generation: Rc<Cell<u64>>,
    slide: Option<adw::TimedAnimation>,
}

/// One drawn tile: its tab, its Fixed position and its size.
type VisualState = (TabId, (f64, f64), (i32, i32));

type DisplayedFolder = Rc<RefCell<Option<PathBuf>>>;

struct Tile {
    id: TabId,
    outer: gtk::Box,
    frame: gtk::Box,
    grid_plane: gtk::Fixed,
    grid: gtk::ScrolledWindow,
    /// The title bar inside the frame's top edge (P2bo).
    bar: gtk::CenterBox,
    title: gtk::Label,
    view: Rc<FolderView>,
    /// Shared, so `sync_folder` writes the tile's own cell: a cloned
    /// `RefCell` was a copy, so every model event re-listed every tile and
    /// dropped its selection (Claude's review, after Kyle's P2k report).
    displayed_folder: Rc<RefCell<Option<PathBuf>>>,
    gate: Rc<Cell<bool>>,
    _name: String,
}

#[derive(Clone)]
enum Drag {
    Tile {
        from: TabId,
        from_index: usize,
        grab: (i32, i32),
        press: (i32, i32),
        targets: Vec<Rect>,
        /// The scroll (x, y) when the drag started, restored on a cancel or
        /// an invalid drop.
        start_scroll: (f64, f64),
    },
    /// The border on the right of `column`. `shown` is every column's drawn
    /// width in design px when the drag started.
    Width {
        column: usize,
        shown: Vec<i32>,
        press_x: i32,
    },
    Height {
        column: usize,
        border: usize,
        heights: Vec<i32>,
        press_y: i32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cursor {
    None,
    Width,
    Height,
}

impl Cursor {
    fn name(self) -> Option<&'static str> {
        match self {
            Cursor::None => None,
            Cursor::Width => Some("ew-resize"),
            Cursor::Height => Some("ns-resize"),
        }
    }
}

struct Inner {
    window: WindowId,
    process: Weak<Process>,
    status: Rc<crate::folder::StatusLine>,
    /// The scroller and the Add Column button beside it (P2bp, as Text).
    root: gtk::Box,
    add: gtk::Button,
    outer: gtk::ScrolledWindow,
    fixed: gtk::Fixed,
    line: gtk::Box,
    tiles: RefCell<Vec<Tile>>,
    slots: RefCell<HashMap<TabId, Slot>>,
    model: RefCell<LayoutState>,
    preview: RefCell<Option<LayoutState>>,
    view: Cell<(i32, i32)>,
    scale: Cell<f64>,
    scroll: Cell<i32>,
    drag: RefCell<Option<Drag>>,
    focused: Cell<Option<TabId>>,
    menu_blocked: Cell<bool>,
    cursor: Cell<Cursor>,
    scroll_pending: Cell<bool>,
    /// The pane gap in design px (`[view] split_gap`).
    gap: Cell<u32>,
    /// The horizontal scroll, in content px.
    hscroll: Cell<i32>,
    /// The pointer in viewport coordinates during a tile drag, for edge
    /// scrolling, and whether the edge-scroll tick runs.
    edge_pointer: Cell<Option<(f64, f64)>>,
    edge_ticking: Cell<bool>,
    /// The running scroll-into-view animation.
    focus_scroll: RefCell<Option<adw::TimedAnimation>>,
    /// The last summary line logged, so scrolling doesn't repeat it.
    last_summary: RefCell<String>,
}

#[derive(Clone)]
pub struct SplitView {
    inner: Rc<Inner>,
}

impl SplitView {
    pub fn new(
        process: &Rc<Process>,
        window: WindowId,
        status: Rc<crate::folder::StatusLine>,
        scale: f64,
    ) -> Self {
        let fixed = gtk::Fixed::new();
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        line.add_css_class("gl-drop-line");
        line.set_visible(false);
        fixed.put(&line, 0.0, 0.0);
        line.set_size_request(1, scaled(LINE_THIN, 1.0).max(1));

        let outer = gtk::ScrolledWindow::new();
        outer.set_child(Some(&fixed));
        // P2bp: columns past the minimum width scroll sideways.
        outer.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        outer.set_propagate_natural_width(false);
        outer.set_propagate_natural_height(false);
        outer.set_vexpand(true);
        outer.set_hexpand(true);

        // From gimbal-text 65131ff: crates/gt-ui/src/split.rs. The Add Column
        // button sits in its own strip right of the scroller, so it stays at
        // the visible right edge and never covers a tile.
        let root = gtk::Box::new(gtk::Orientation::Horizontal, scaled(GAP_S, scale));
        root.add_css_class("gl-split");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.append(&outer);
        let add = gtk::Button::new();
        add.add_css_class("gl-icon-button");
        add.add_css_class("gl-split-add");
        add.set_valign(gtk::Align::Start);
        add.set_tooltip_text(Some("Add Column"));
        add.update_property(&[gtk::accessible::Property::Label("Add Column")]);
        add.set_child(Some(&gtk::Image::from_icon_name("list-add-symbolic")));
        root.append(&add);
        let gap = process.split_gap();

        let this = Self {
            inner: Rc::new(Inner {
                window,
                process: Rc::downgrade(process),
                status,
                root,
                add,
                outer,
                fixed,
                line,
                tiles: RefCell::new(Vec::new()),
                slots: RefCell::new(HashMap::new()),
                model: RefCell::new(LayoutState {
                    columns: Vec::new(),
                    heights: Vec::new(),
                    widths: Vec::new(),
                }),
                preview: RefCell::new(None),
                view: Cell::new((1200, 1280)),
                scale: Cell::new(scale),
                scroll: Cell::new(0),
                drag: RefCell::new(None),
                focused: Cell::new(None),
                menu_blocked: Cell::new(false),
                cursor: Cell::new(Cursor::None),
                scroll_pending: Cell::new(false),
                gap: Cell::new(gap),
                hscroll: Cell::new(0),
                edge_pointer: Cell::new(None),
                edge_ticking: Cell::new(false),
                focus_scroll: RefCell::new(None),
                last_summary: RefCell::new(String::new()),
            }),
        };
        this.wire();
        this
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root
    }

    /// The pane gap changed (`view.split-gap-*`): relay out with motion,
    /// keeping hand widths and heights.
    pub fn set_gap(&self, gap: u32) {
        if self.inner.gap.replace(gap) == gap {
            return;
        }
        crate::log!("split", "pane gap {gap} px");
        self.inner.refresh_joins();
        self.inner.relayout(true);
    }

    pub fn show(&self, window: &Window, group: &Group, restore: bool) {
        self.inner.show(window, group, restore);
    }

    pub fn set_scale(&self, scale: f64) {
        self.inner.scale.set(scale);
        let views: Vec<Rc<FolderView>> = self
            .inner
            .tiles
            .borrow()
            .iter()
            .map(|tile| tile.view.clone())
            .collect();
        for view in views {
            view.apply_scale(scale);
        }
        self.inner.relayout(false);
    }

    /// Give the focused tile's grid the keyboard again after a transient page.
    pub fn focus_focused(&self) {
        let Some(id) = self.inner.focused.get() else {
            return;
        };
        if let Some(view) = self.inner.view_of(id) {
            view.grab_grid_focus();
        }
    }

    pub fn blur(&self) {
        for tile in self.inner.tiles.borrow().iter() {
            tile.gate.set(false);
        }
    }

    /// Drop folder monitors, thumbnail demand and folder-size walks in every
    /// tile showing a folder under one mount root.
    pub fn release_root(&self, root: &Path) -> usize {
        let tiles: Vec<(Rc<FolderView>, DisplayedFolder)> = self
            .inner
            .tiles
            .borrow()
            .iter()
            .map(|tile| (tile.view.clone(), tile.displayed_folder.clone()))
            .collect();
        let mut released = 0;
        for (view, displayed) in tiles {
            if view.release_root(root) {
                *displayed.borrow_mut() = None;
                released += 1;
            }
        }
        released
    }

    /// Re-read every administrator tile. Returns how many were re-read.
    pub fn reload_admin(&self) -> usize {
        let views: Vec<Rc<FolderView>> = self
            .inner
            .tiles
            .borrow()
            .iter()
            .map(|tile| tile.view.clone())
            .collect();
        views.iter().filter(|view| view.reload_if_admin()).count()
    }

    pub fn reload_focused(&self) {
        let Some(id) = self.inner.focused.get() else {
            return;
        };
        if let Some(view) = self.inner.view_of(id) {
            view.reload();
        }
    }

    pub fn listed_names(&self) -> Vec<OsString> {
        let Some(id) = self.inner.focused.get() else {
            return Vec::new();
        };
        self.inner
            .view_of(id)
            .map(|view| view.listed_names())
            .unwrap_or_default()
    }

    /// Scroll one name into view in the focused tile.
    pub fn reveal_name(&self, name: &std::ffi::OsStr) -> bool {
        let Some(id) = self.inner.focused.get() else {
            return false;
        };
        self.inner
            .view_of(id)
            .is_some_and(|view| view.reveal_name(name))
    }

    pub fn refresh_sort(&self, folder: Option<&Path>) {
        let Some(process) = self.inner.process.upgrade() else {
            return;
        };
        let tiles: Vec<(Rc<FolderView>, Option<PathBuf>)> = self
            .inner
            .tiles
            .borrow()
            .iter()
            .map(|tile| (tile.view.clone(), tile.displayed_folder.borrow().clone()))
            .collect();
        for (view, shown) in tiles {
            let Some(shown) = shown else {
                continue;
            };
            if folder.is_none_or(|folder| folder == shown) {
                let rule = {
                    let config = process.config.borrow();
                    config.config().sort_for(&shown)
                };
                view.set_sort(rule);
            }
        }
    }

    pub fn cancel_drag(&self) -> bool {
        self.inner.cancel_drag()
    }

    fn wire(&self) {
        let weak = Rc::downgrade(&self.inner);
        self.inner
            .outer
            .vadjustment()
            .connect_notify_local(Some("page-size"), move |adj, _| {
                if let Some(inner) = weak.upgrade() {
                    let size = adj.page_size() as i32;
                    if size > 0 && inner.view.get().1 != size {
                        inner.view.set((inner.view.get().0, size));
                        inner.relayout(false);
                    }
                }
            });
        let weak = Rc::downgrade(&self.inner);
        self.inner
            .outer
            .hadjustment()
            .connect_notify_local(Some("page-size"), move |adj, _| {
                if let Some(inner) = weak.upgrade() {
                    let size = adj.page_size() as i32;
                    if size > 0 && inner.view.get().0 != size {
                        inner.view.set((size, inner.view.get().1));
                        inner.relayout(false);
                    }
                }
            });
        let weak = Rc::downgrade(&self.inner);
        self.inner
            .outer
            .vadjustment()
            .connect_value_changed(move |adj| {
                if let Some(inner) = weak.upgrade() {
                    let value = adj.value().round() as i32;
                    if inner.scroll.get() != value {
                        inner.scroll.set(value);
                        inner.schedule_scroll();
                    }
                }
            });
        // Sideways scrolling moves nothing in content coordinates; it is only
        // remembered for the log.
        let weak = Rc::downgrade(&self.inner);
        self.inner
            .outer
            .hadjustment()
            .connect_value_changed(move |adj| {
                if let Some(inner) = weak.upgrade() {
                    inner.hscroll.set(adj.value().round() as i32);
                }
            });

        let weak = Rc::downgrade(&self.inner);
        self.inner.add.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade()
                && let Some(process) = inner.process.upgrade()
            {
                process.dispatch_for_window(
                    inner.window,
                    fm_core::command::Caller::Ui,
                    fm_core::command::Invocation::new("split.add-column", Vec::new()),
                );
            }
        });

        let drag = gtk::GestureDrag::new();
        let weak = Rc::downgrade(&self.inner);
        drag.connect_drag_begin(move |gesture, sx, sy| {
            if let Some(inner) = weak.upgrade() {
                inner.begin_drag(gesture, sx, sy);
            }
        });
        let weak = Rc::downgrade(&self.inner);
        drag.connect_drag_update(move |gesture, dx, dy| {
            if let Some(inner) = weak.upgrade() {
                inner.update_drag(gesture, dx, dy);
            }
        });
        let weak = Rc::downgrade(&self.inner);
        drag.connect_drag_end(move |gesture, dx, dy| {
            if let Some(inner) = weak.upgrade() {
                inner.end_drag(gesture, dx, dy);
            }
        });
        let weak = Rc::downgrade(&self.inner);
        drag.connect_cancel(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                inner.cancel_drag();
            }
        });
        self.inner.fixed.add_controller(drag);

        let reset = gtk::GestureClick::new();
        reset.set_button(1);
        let weak = Rc::downgrade(&self.inner);
        reset.connect_pressed(move |_, n_press, x, y| {
            if n_press >= 2
                && let Some(inner) = weak.upgrade()
            {
                inner.reset_border(x, y);
            }
        });
        self.inner.fixed.add_controller(reset);

        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(&self.inner);
        motion.connect_motion(move |_, x, y| {
            if let Some(inner) = weak.upgrade() {
                inner.hover(x, y);
            }
        });
        let weak = Rc::downgrade(&self.inner);
        motion.connect_leave(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.set_cursor(Cursor::None);
            }
        });
        self.inner.fixed.add_controller(motion);
    }
}

/// The pointer in the Fixed's content space.
fn pointer_in_fixed<W: IsA<gtk::Widget>>(
    fixed: &W,
    event: Option<&gdk::Event>,
) -> Option<(f64, f64)> {
    let (sx, sy) = event?.position()?;
    let transform = fixed
        .native()
        .map(|native| native.surface_transform())
        .unwrap_or((0.0, 0.0));
    let root = fixed.root()?;
    let bounds = fixed.compute_bounds(&root)?;
    Some((
        sx - transform.0 - bounds.x() as f64,
        sy - transform.1 - bounds.y() as f64,
    ))
}

fn folder_name(folder: &Path) -> String {
    match folder.file_name() {
        Some(name) if !name.is_empty() => name.to_string_lossy().into_owned(),
        _ => folder.display().to_string(),
    }
}

fn default_rule() -> SortRule {
    SortRule {
        by: SortBy::Name,
        order: SortOrder::Ascending,
        folders_first: true,
    }
}

/// The pure `layout`, under a name no local variable shadows.
fn split_layout(state: &LayoutState, view: Viewport) -> Vec<Vec<Rect>> {
    layout(state, view)
}

fn flatten(columns: &Columns) -> Vec<TabId> {
    columns.iter().flatten().copied().collect()
}

impl Inner {
    fn viewport(&self) -> Viewport {
        let (w, h) = self.view.get();
        Viewport {
            w,
            h,
            scale: self.scale.get(),
            gap: self.gap.get(),
        }
    }

    fn current_layout(&self) -> LayoutState {
        self.preview
            .borrow()
            .clone()
            .unwrap_or_else(|| self.model.borrow().clone())
    }

    fn rects(&self) -> (Vec<TabId>, Vec<Rect>) {
        let layout = self.current_layout();
        let order = flatten(&layout.columns);
        let view = self.viewport();
        let mut slots = split_layout(&layout, view);
        offset_slots(&mut slots, view, self.scroll.get());
        let rects = rects_by_tile(&order, &layout.columns, &slots);
        (order, rects)
    }

    /// The committed (or previewed) layout's slots before the pinned-column
    /// offsets, for the body size.
    fn base_slots(&self) -> Vec<Vec<Rect>> {
        split_layout(&self.current_layout(), self.viewport())
    }

    fn view_of(&self, id: TabId) -> Option<Rc<FolderView>> {
        self.tiles
            .borrow()
            .iter()
            .find(|tile| tile.id == id)
            .map(|tile| tile.view.clone())
    }

    fn show(self: &Rc<Self>, window: &Window, group: &Group, restore: bool) {
        let old_columns = self.model.borrow().columns.len();
        *self.model.borrow_mut() = LayoutState::from_layout(&group.layout);
        let order = flatten(&group.layout.columns);
        self.sync_tiles(&order, window, group, restore);
        let previous = self.focused.replace(Some(window.focused_tab));
        self.update_gates(window.focused_tab);
        let (order, rects) = self.rects();
        if rects.iter().any(|rect| rect.w > 0 && rect.h > 0) {
            self.place_all(&order, &rects, true);
        }
        self.refresh_classes(window.focused_tab);
        self.refresh_joins();
        self.log_layout();
        // P2bp, as Text: the focused tile scrolls into view when the focus
        // moves to it, or when a column comes or goes around it.
        if previous != Some(window.focused_tab) || old_columns != group.layout.columns.len() {
            self.schedule_focus_scroll(window.focused_tab);
        }
    }

    /// At a 0 px gap the tiles touch: each frame drops the border it shares
    /// with the next tile and squares the corners that meet, so one line is
    /// drawn instead of two (Gimbal Text's M2c3 join classes).
    fn refresh_joins(&self) {
        let joined = self.gap.get() == 0;
        let columns = self.model.borrow().columns.clone();
        let count = columns.len();
        for tile in self.tiles.borrow().iter() {
            let place = columns.iter().enumerate().find_map(|(column, tiles)| {
                tiles
                    .iter()
                    .position(|id| *id == tile.id)
                    .map(|row| (column, row, tiles.len()))
            });
            let (left, right, top, bottom) = match place {
                Some((column, row, rows)) if joined => {
                    (column > 0, column + 1 < count, row > 0, row + 1 < rows)
                }
                _ => (false, false, false, false),
            };
            for (class, on) in [
                ("join-left", left),
                ("join-right", right),
                ("join-top", top),
                ("join-bottom", bottom),
            ] {
                if on {
                    tile.frame.add_css_class(class);
                } else {
                    tile.frame.remove_css_class(class);
                }
            }
        }
    }

    /// Scroll `id` into view once GTK has the new layout's adjustments.
    fn schedule_focus_scroll(self: &Rc<Self>, id: TabId) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade()
                && inner.drag.borrow().is_none()
                && inner.focused.get() == Some(id)
            {
                inner.scroll_into_view(id, true);
            }
        });
    }

    /// Bring the tile into view on both axes with the shared motion, keeping
    /// a pane gap of margin where the body allows it.
    fn scroll_into_view(self: &Rc<Self>, id: TabId, wait_for_range: bool) {
        let (order, rects) = self.rects();
        let Some(rect) = order
            .iter()
            .position(|candidate| *candidate == id)
            .and_then(|index| rects.get(index).copied())
        else {
            return;
        };
        let hadj = self.outer.hadjustment();
        let vadj = self.outer.vadjustment();
        let view = self.viewport();
        let margin = view.gap_px();
        // Clamp to the body this layout asks for, not the adjustment's upper:
        // right after Add Column GTK hasn't grown the range yet, and the
        // animation's later frames land once it has.
        let (body_w, body_h) = body_size(&self.base_slots(), view);
        let target = |adj: &gtk::Adjustment, start: i32, end: i32, body: i32| -> f64 {
            let value = adj.value();
            let page = adj.page_size();
            let (start, end) = (f64::from(start - margin), f64::from(end + margin));
            let wanted = if start < value {
                start
            } else if end > value + page {
                (end - page).min(start)
            } else {
                value
            };
            wanted.clamp(0.0, (f64::from(body) - page).max(0.0))
        };
        let x = target(&hadj, rect.x, rect.x + rect.w, body_w);
        // A stuck or pinned tile is already at the view's top; only a tile
        // below the view, or a tall column's tile above it, moves the view.
        let y = target(
            &vadj,
            rect.y,
            rect.y + rect.h.min(vadj.page_size() as i32),
            body_h,
        );
        let (from_x, from_y) = (hadj.value(), vadj.value());
        if (x - from_x).abs() < 0.5 && (y - from_y).abs() < 0.5 {
            return;
        }
        // Right after Add Column the adjustment still has the old range, and
        // every animation frame would clamp to it. Wait once for GTK to grow
        // the range, then scroll.
        let short = |adj: &gtk::Adjustment, value: f64| value + adj.page_size() > adj.upper() + 0.5;
        if wait_for_range && (short(&hadj, x) || short(&vadj, y)) {
            let adj = if short(&hadj, x) { hadj } else { vadj };
            let handler: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::new(RefCell::new(None));
            let weak = Rc::downgrade(self);
            let handler_in = handler.clone();
            let id_handler = adj.connect_notify_local(Some("upper"), move |adj, _| {
                if let Some(handler) = handler_in.borrow_mut().take() {
                    adj.disconnect(handler);
                }
                if let Some(inner) = weak.upgrade()
                    && inner.focused.get() == Some(id)
                {
                    inner.scroll_into_view(id, false);
                }
            });
            *handler.borrow_mut() = Some(id_handler);
            return;
        }
        crate::log!(
            "split",
            "scroll to tile {id}: x {from_x:.0} -> {x:.0}, y {from_y:.0} -> {y:.0}"
        );
        if let Some(old) = self.focus_scroll.borrow_mut().take() {
            old.skip();
        }
        let target = adw::CallbackAnimationTarget::new(move |v| {
            hadj.set_value(from_x + (x - from_x) * v);
            vadj.set_value(from_y + (y - from_y) * v);
        });
        let animation = adw::TimedAnimation::new(&self.outer, 0.0, 1.0, motion::ms(200), target);
        *self.focus_scroll.borrow_mut() = Some(animation.clone());
        animation.play();
    }

    fn sync_tiles(self: &Rc<Self>, order: &[TabId], window: &Window, group: &Group, restore: bool) {
        let current: Vec<TabId> = self.tiles.borrow().iter().map(|tile| tile.id).collect();
        for id in order {
            if !current.contains(id)
                && let Some(tab) = group.tab(*id)
            {
                self.add_tile(*id, &folder_name(&tab.folder));
            }
        }
        let stale: Vec<TabId> = self
            .tiles
            .borrow()
            .iter()
            .map(|tile| tile.id)
            .filter(|id| !order.contains(id))
            .collect();
        for id in stale {
            self.remove_tile(id);
        }
        let ids: Vec<TabId> = self.tiles.borrow().iter().map(|tile| tile.id).collect();
        for id in ids {
            self.sync_folder(id, window, group, restore);
        }
    }

    fn add_tile(self: &Rc<Self>, id: TabId, name: &str) {
        let Some(process) = self.process.upgrade() else {
            return;
        };
        let scale = self.scale.get();
        let gate = Rc::new(Cell::new(false));
        let view = FolderView::new(
            &process,
            self.window,
            self.status.clone(),
            scale,
            Some(id),
            Some(gate.clone()),
        );
        let (outer, frame, grid_plane, grid, bar, title, close) = tile_widget(name, &view);

        self.fixed.put(&outer, 0.0, 0.0);
        outer.set_size_request(1, 1);

        attach_handlers(Rc::downgrade(self), id, &outer, &bar, &close);
        crate::log!(
            "split",
            "tile bar {} px; pill band removed: +{} px per tile",
            tile_bar_height(scale),
            scaled(CONTROL_H, scale) + scaled(GAP_S, scale)
                - tile_bar_height(scale)
                - scaled(LINE_THIN, scale)
        );

        self.tiles.borrow_mut().push(Tile {
            id,
            outer,
            frame,
            grid_plane,
            grid,
            bar,
            title,
            view,
            displayed_folder: Rc::new(RefCell::new(None)),
            gate,
            _name: name.to_string(),
        });
        self.slots.borrow_mut().insert(
            id,
            Slot {
                pos: Rc::new(Cell::new((0.0, 0.0))),
                size: Rc::new(Cell::new((1, 1))),
                generation: Rc::new(Cell::new(0)),
                slide: None,
            },
        );
    }

    fn remove_tile(&self, id: TabId) {
        let removed = {
            let mut tiles = self.tiles.borrow_mut();
            tiles
                .iter()
                .position(|tile| tile.id == id)
                .map(|index| tiles.remove(index))
        };
        if let Some(tile) = removed {
            self.bump_gen(id);
            self.fixed.remove(&tile.outer);
            self.slots.borrow_mut().remove(&id);
            if let Some(Drag::Tile { from, .. }) = self.drag.borrow().clone()
                && from == id
            {
                *self.drag.borrow_mut() = None;
            }
        }
    }

    fn sync_folder(self: &Rc<Self>, id: TabId, window: &Window, group: &Group, restore: bool) {
        let Some(tab) = group.tab(id) else {
            return;
        };
        let (view, displayed, gate, bar, title) = {
            let tiles = self.tiles.borrow();
            let Some(tile) = tiles.iter().find(|tile| tile.id == id) else {
                return;
            };
            (
                tile.view.clone(),
                tile.displayed_folder.clone(),
                tile.gate.clone(),
                tile.bar.clone(),
                tile.title.clone(),
            )
        };
        let folder = tab.folder.clone();
        let changed = displayed.borrow().as_ref() != Some(&folder);
        if changed {
            let first = displayed.borrow().is_none();
            let back_or_forward = restore && !first;
            let restore_anchor = first || back_or_forward;
            let anchor = if restore_anchor {
                tab.scroll_anchor.clone()
            } else {
                None
            };
            let rule = self
                .process
                .upgrade()
                .map(|process| process.config.borrow().config().sort_for(&folder))
                .unwrap_or_else(default_rule);
            view.set_folder(&folder, rule, anchor, restore_anchor, back_or_forward);
            // The tile's bar names its folder, so it follows navigation
            // inside the tile (Kyle, after P2k: it kept the first name).
            let name = folder_name(&folder);
            title.set_text(&name);
            bar.update_property(&[gtk::accessible::Property::Label(name.as_str())]);
            bar.set_tooltip_text(Some(&folder.display().to_string()));
            if self.drag.borrow().is_some() {
                bar.set_has_tooltip(false);
            }
            *displayed.borrow_mut() = Some(folder);
        }
        gate.set(id == window.focused_tab);
        view.set_selection(&tab.selection);
        if id == window.focused_tab {
            view.refresh_status();
        }
    }

    fn update_gates(&self, focused: TabId) {
        for tile in self.tiles.borrow().iter() {
            let on = tile.id == focused;
            tile.gate.set(on);
            tile.view.set_status_gate(on);
        }
    }

    fn refresh_classes(&self, focused: TabId) {
        for tile in self.tiles.borrow().iter() {
            tile.frame.remove_css_class("focused");
            if tile.id == focused {
                tile.frame.add_css_class("focused");
            }
        }
    }

    fn place_all(self: &Rc<Self>, order: &[TabId], rects: &[Rect], animate: bool) {
        // The body's size sets both scroll ranges: wider than the view once
        // the columns pass their minimum width (P2bp).
        let (body_w, body_h) = body_size(&self.base_slots(), self.viewport());
        self.fixed.set_size_request(body_w, body_h);
        for (index, id) in order.iter().enumerate() {
            let Some(rect) = rects.get(index).copied() else {
                continue;
            };
            let Some(tile) = self.tile_parts(*id) else {
                continue;
            };
            let fresh = self
                .slots
                .borrow()
                .get(id)
                .map(|slot| slot.size.get().0 <= 1)
                .unwrap_or(true);
            if animate && !fresh {
                self.slide_to(*id, &tile.outer, rect);
            } else {
                self.set_rect(*id, &tile.outer, rect);
            }
        }
    }

    fn tile_parts(&self, id: TabId) -> Option<TileParts> {
        self.tiles
            .borrow()
            .iter()
            .find(|tile| tile.id == id)
            .map(|tile| TileParts {
                outer: tile.outer.clone(),
                frame: tile.frame.clone(),
                grid_plane: tile.grid_plane.clone(),
                grid: tile.grid.clone(),
            })
    }

    fn relayout(self: &Rc<Self>, animate: bool) {
        let (order, rects) = self.rects();
        if !self.tiles.borrow().is_empty() && rects.iter().all(|r| r.w <= 0 || r.h <= 0) {
            return;
        }
        self.place_all(&order, &rects, animate);
        if self.drag.borrow().is_none() {
            self.log_layout();
        }
    }

    /// One line per layout: the model's columns, heights and share, every
    /// tile's rect and every title bar's drawn position (content coordinates).
    fn log_layout(&self) {
        let layout = self.current_layout();
        let (order, rects) = self.rects();
        let view = self.viewport();
        let scroll = self.scroll.get();
        let scale = view.scale;
        let bars: Vec<(TabId, Rect)> = order
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                rects
                    .get(index)
                    .map(|rect| (*id, bar_rect(*rect, scroll, view.h, scale)))
            })
            .collect();
        let actual: Vec<VisualState> = order
            .iter()
            .filter_map(|id| {
                self.slots
                    .borrow()
                    .get(id)
                    .map(|slot| (*id, slot.pos.get(), slot.size.get()))
            })
            .collect();
        let bar_actual: Vec<(TabId, (i32, i32))> = self
            .tiles
            .borrow()
            .iter()
            .map(|tile| (tile.id, (tile.bar.width(), tile.bar.height())))
            .collect();
        crate::log_verbose!(
            "split",
            "layout columns {:?} heights {:?} widths {:?} at scale {scale:.2}; rects {rects:?}; bars {bars:?}; actual {actual:?}; bar sizes {bar_actual:?}",
            layout.columns,
            layout.heights,
            layout.widths
        );
        // One line per distinct layout (P2bp): the drawn column widths, the
        // body against the view, and the horizontal scroll.
        let slots = self.base_slots();
        let widths: Vec<i32> = slots
            .iter()
            .filter_map(|column| column.first().map(|rect| rect.w))
            .collect();
        let (body_w, _) = body_size(&slots, view);
        let summary = format!(
            "{} columns, widths {widths:?}, gap {} px, body {body_w} of {}, scroll x={}",
            layout.columns.len(),
            view.gap,
            view.w,
            self.hscroll.get()
        );
        if *self.last_summary.borrow() != summary {
            crate::log!("split", "{summary}");
            *self.last_summary.borrow_mut() = summary;
        }
    }

    fn schedule_scroll(self: &Rc<Self>) {
        if self.scroll_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.scroll_pending.set(false);
                if inner.drag.borrow().is_none() {
                    inner.relayout(false);
                }
            }
        });
    }

    fn set_visual(&self, id: TabId, widget: &gtk::Box, x: f64, y: f64, w: i32, h: i32) {
        if let Some(slot) = self.slots.borrow().get(&id) {
            slot.pos.set((x, y));
            slot.size.set((w, h));
        }
        self.fixed.move_(widget, x, y);
        widget.set_size_request(w, h);
    }

    fn bump_gen(&self, id: TabId) {
        if let Some(slot) = self.slots.borrow().get(&id) {
            slot.generation.set(slot.generation.get() + 1);
        }
    }

    fn set_rect(&self, id: TabId, widget: &gtk::Box, rect: Rect) {
        self.bump_gen(id);
        if let Some(slot) = self.slots.borrow_mut().get_mut(&id) {
            slot.slide = None;
        }
        self.set_visual(id, widget, rect.x as f64, rect.y as f64, rect.w, rect.h);
        self.place_parts(id, rect);
    }

    fn slide_to(self: &Rc<Self>, id: TabId, widget: &gtk::Box, end: Rect) {
        let (start, size) = {
            let slots = self.slots.borrow();
            let Some(slot) = slots.get(&id) else {
                return;
            };
            (slot.pos.get(), slot.size.get())
        };
        let (ex, ey) = (end.x as f64, end.y as f64);
        if (start.0 - ex).abs() < 0.5 && (start.1 - ey).abs() < 0.5 && size == (end.w, end.h) {
            self.set_rect(id, widget, end);
            return;
        }
        let generation_cell = {
            let slots = self.slots.borrow();
            let Some(slot) = slots.get(&id) else {
                return;
            };
            slot.generation.clone()
        };
        let generation = generation_cell.get() + 1;
        generation_cell.set(generation);
        let (cell, size_cell) = {
            let slots = self.slots.borrow();
            let Some(slot) = slots.get(&id) else {
                return;
            };
            (slot.pos.clone(), slot.size.clone())
        };
        let weak = Rc::downgrade(self);
        let fixed = self.fixed.clone();
        let widget = widget.clone();
        let animation_widget = widget.clone();
        let (start_w, start_h) = size;
        let target = adw::CallbackAnimationTarget::new(move |v| {
            if generation_cell.get() != generation {
                return;
            }
            let x = start.0 + (ex - start.0) * v;
            let y = start.1 + (ey - start.1) * v;
            let width = (start_w as f64 + (end.w - start_w) as f64 * v).round() as i32;
            let height = (start_h as f64 + (end.h - start_h) as f64 * v).round() as i32;
            let width = width.max(1);
            let height = height.max(1);
            cell.set((x, y));
            size_cell.set((width, height));
            fixed.move_(&widget, x, y);
            widget.set_size_request(width, height);
            if let Some(inner) = weak.upgrade() {
                inner.place_parts(
                    id,
                    Rect {
                        x: x.round() as i32,
                        y: y.round() as i32,
                        w: width,
                        h: height,
                    },
                );
            }
        });
        let animation =
            adw::TimedAnimation::new(&animation_widget, 0.0, 1.0, motion::ms(200), target);
        if let Some(slot) = self.slots.borrow_mut().get_mut(&id) {
            slot.slide = Some(animation.clone());
        }
        animation.play();
    }

    fn place_parts(&self, id: TabId, rect: Rect) {
        let view = self.viewport();
        let top = frame_top(rect, self.scroll.get(), view.h, self.scale.get());
        self.apply_parts(id, rect, top);
    }

    /// Move the frame's top `top` px down its slot (a stuck tile) and the
    /// grid up by the same, so the grid's bottom stays where it was.
    fn apply_parts(&self, id: TabId, rect: Rect, top: i32) {
        let Some(tile) = self.tile_parts(id) else {
            return;
        };
        if tile.frame.margin_top() != top {
            tile.frame.set_margin_top(top);
        }
        let (w, h) = grid_size(rect, self.scale.get());
        tile.grid.set_size_request(w, h);
        tile.grid_plane.move_(&tile.grid, 0.0, -(top as f64));
    }

    /// A dragged tile keeps its natural geometry: its bar at its own top.
    fn place_dragged(&self, id: TabId, widget: &gtk::Box, rect: Rect) {
        self.set_visual(id, widget, rect.x as f64, rect.y as f64, rect.w, rect.h);
        self.apply_parts(id, rect, 0);
    }

    /// Hide every bar's tooltip while a tile drag runs, and bring them back
    /// after (Gimbal Text's M2c3: a dragged bar's tooltip stayed on screen).
    fn set_bar_tooltips(&self, on: bool) {
        for tile in self.tiles.borrow().iter() {
            tile.bar.set_has_tooltip(on);
        }
    }

    fn begin_drag(self: &Rc<Self>, gesture: &gtk::GestureDrag, sx: f64, sy: f64) {
        let button = gesture.current_button();
        if button != 0 && button != 1 {
            return;
        }
        let (order, rects) = self.rects();
        let view = self.viewport();
        let scroll = self.scroll.get();
        let scale = view.scale;
        let (px, py) = pointer_in_fixed(&self.fixed, gesture.current_event().as_ref())
            .map(|(x, y)| (x.round() as i32, y.round() as i32))
            .unwrap_or((sx.round() as i32, sy.round() as i32));
        let slots = slots_of(&self.current_layout().columns, &order, &rects);
        let border = border_at(&slots, px, py, scroll, view);
        crate::log!("split", "border press at ({px}, {py}) hit {border:?}");
        if let Some(id) = bar_at(&order, &rects, px, py, scroll, view.h, scale) {
            let Some(index) = order.iter().position(|candidate| *candidate == id) else {
                return;
            };
            let Some(rect) = rects.get(index).copied() else {
                return;
            };
            self.start_tile_drag(id, index, rect, px, py, rects);
            return;
        }
        let Some(border) = border else {
            return;
        };
        let layout = self.current_layout();
        match border {
            Border::Width(column) => {
                // Text's M2c2: capture every drawn width in design px, so the
                // drag changes only the column on the border's left and
                // pushes the ones after it.
                let shown: Vec<i32> = slots
                    .iter()
                    .map(|column| {
                        column
                            .first()
                            .map(|rect| (f64::from(rect.w) / scale).round() as i32)
                            .unwrap_or(0)
                    })
                    .collect();
                *self.preview.borrow_mut() = Some(layout);
                *self.drag.borrow_mut() = Some(Drag::Width {
                    column,
                    shown,
                    press_x: px,
                });
                crate::log!(
                    "split",
                    "resizing the border right of column {column} from x {px}"
                );
            }
            Border::Heights { column, row } => {
                let f = view.frame();
                let total: usize = layout.columns.iter().map(Vec::len).sum();
                let heights = match &layout.heights[column] {
                    Heights::Default => slots[column]
                        .iter()
                        .map(|r| (r.h as f64 / scale).round() as i32)
                        .collect(),
                    Heights::Hand(_) => stored_heights(
                        &layout.heights[column],
                        layout.columns[column].len(),
                        f.inner_h,
                        f.gutter,
                        half_floor(total, &f),
                        scale,
                    ),
                };
                *self.preview.borrow_mut() = Some(layout);
                *self.drag.borrow_mut() = Some(Drag::Height {
                    column,
                    border: row,
                    heights,
                    press_y: py,
                });
                crate::log!("split", "resizing column {column} at border {row}");
            }
        }
    }

    fn start_tile_drag(
        self: &Rc<Self>,
        id: TabId,
        index: usize,
        rect: Rect,
        px: i32,
        py: i32,
        rects: Vec<Rect>,
    ) {
        let Some(tile) = self.tile_parts(id) else {
            return;
        };
        *self.drag.borrow_mut() = Some(Drag::Tile {
            from: id,
            from_index: index,
            grab: (px - rect.x, py - rect.y),
            press: (px, py),
            targets: rects,
            start_scroll: (
                self.outer.hadjustment().value(),
                self.outer.vadjustment().value(),
            ),
        });
        let current = self.current_layout();
        *self.preview.borrow_mut() = Some(current);
        self.bump_gen(id);
        if let Some(slot) = self.slots.borrow_mut().get_mut(&id) {
            slot.slide = None;
        }
        self.set_bar_tooltips(false);
        if self.fixed.last_child().as_ref() != Some(tile.outer.upcast_ref::<gtk::Widget>()) {
            let last = self.fixed.last_child();
            tile.outer.insert_after(&self.fixed, last.as_ref());
        }
        self.place_dragged(id, &tile.outer, rect);
    }

    fn update_drag(self: &Rc<Self>, gesture: &gtk::GestureDrag, dx: f64, dy: f64) {
        let Some(drag) = self.drag.borrow().clone() else {
            return;
        };
        match drag {
            Drag::Tile {
                from,
                from_index,
                grab,
                press,
                targets,
                ..
            } => {
                let (px, py) = pointer_in_fixed(&self.fixed, gesture.current_event().as_ref())
                    .map(|(x, y)| (x.round() as i32, y.round() as i32))
                    .unwrap_or((press.0 + dx.round() as i32, press.1 + dy.round() as i32));
                // The pointer against the visible area, for edge scrolling.
                let vx = f64::from(px) - self.outer.hadjustment().value();
                let vy = f64::from(py) - self.outer.vadjustment().value();
                self.edge_pointer.set(Some((vx, vy)));
                self.ensure_edge_tick();
                self.update_tile_drag(from, from_index, grab, press, targets, px, py);
            }
            Drag::Width {
                column,
                shown,
                press_x,
            } => {
                let view = self.viewport();
                let (px, _) = pointer_in_fixed(&self.fixed, gesture.current_event().as_ref())
                    .map(|(x, _)| (x.round() as i32, 0))
                    .unwrap_or((press_x + dx.round() as i32, 0));
                let design_dx = (f64::from(px - press_x) / view.scale).round() as i32;
                let widths = widths_after_drag(&shown, column, design_dx, TILE_MIN_W as i32);
                crate::log!("split", "border drag dx {} widths {widths:?}", px - press_x);
                if let Some(preview) = self.preview.borrow_mut().as_mut() {
                    preview.widths = widths.into_iter().map(Width::Hand).collect();
                }
                self.relayout(false);
            }
            Drag::Height {
                column,
                border,
                heights,
                press_y,
            } => {
                let view = self.viewport();
                let (_, py) = pointer_in_fixed(&self.fixed, gesture.current_event().as_ref())
                    .map(|(_, y)| (0, y.round() as i32))
                    .unwrap_or((0, press_y + dy.round() as i32));
                let dragged = py - press_y;
                let f = view.frame();
                let design_dy = (dragged as f64 / view.scale).round() as i32;
                let visible = (f.inner_h as f64 / view.scale).round() as i32;
                let gap = (f.gutter as f64 / view.scale).round() as i32;
                let pushed = heights_after_push(
                    &heights,
                    border,
                    design_dy,
                    min_slot_height(1.0),
                    visible,
                    gap,
                );
                let shown: Vec<i32> = pushed
                    .shown
                    .iter()
                    .map(|height| scaled(*height as f64, view.scale))
                    .collect();
                crate::log!("split", "border drag dy {dragged} heights {shown:?}");
                if let Some(preview) = self.preview.borrow_mut().as_mut() {
                    preview.heights[column] = Heights::Hand(pushed.stored.clone());
                }
                self.relayout(false);
            }
        }
    }

    /// Scroll the body while a dragged tile is held near an edge of the
    /// visible area, on both axes (Gimbal Text's M2c2). One tick per frame
    /// time; it stops itself when the tile drag ends.
    fn ensure_edge_tick(self: &Rc<Self>) {
        if self.edge_ticking.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if inner.edge_tick() {
                glib::ControlFlow::Continue
            } else {
                inner.edge_ticking.set(false);
                inner.edge_pointer.set(None);
                glib::ControlFlow::Break
            }
        });
    }

    /// One edge-scroll step. Returns whether a tile drag is still running.
    fn edge_tick(self: &Rc<Self>) -> bool {
        let Some(Drag::Tile {
            from,
            from_index,
            grab,
            press,
            targets,
            ..
        }) = self.drag.borrow().clone()
        else {
            return false;
        };
        let Some((vx, vy)) = self.edge_pointer.get() else {
            return true;
        };
        let scale = self.scale.get();
        let band = f64::from(scaled(GAP_2XL * 2.0, scale));
        let fastest = f64::from(scaled(GAP_L, scale));
        let speed = |position: f64, page: f64| -> f64 {
            if position < band {
                -fastest * ((band - position) / band).clamp(0.0, 1.0)
            } else if position > page - band {
                fastest * ((position - (page - band)) / band).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let mut moved = false;
        for (adj, position) in [
            (self.outer.hadjustment(), vx),
            (self.outer.vadjustment(), vy),
        ] {
            let step = speed(position, adj.page_size());
            if step.abs() < 0.5 {
                continue;
            }
            let max = (adj.upper() - adj.page_size()).max(adj.lower());
            let next = (adj.value() + step).clamp(adj.lower(), max);
            if (next - adj.value()).abs() >= 0.5 {
                adj.set_value(next);
                moved = true;
            }
        }
        if moved {
            let px = (vx + self.outer.hadjustment().value()).round() as i32;
            let py = (vy + self.outer.vadjustment().value()).round() as i32;
            self.update_tile_drag(from, from_index, grab, press, targets, px, py);
        }
        true
    }

    /// Put the scroll back where a cancelled or refused tile drag began.
    fn restore_scroll(&self, start: (f64, f64)) {
        self.outer.hadjustment().set_value(start.0);
        self.outer.vadjustment().set_value(start.1);
    }

    #[allow(clippy::too_many_arguments)]
    fn update_tile_drag(
        self: &Rc<Self>,
        from: TabId,
        from_index: usize,
        grab: (i32, i32),
        press: (i32, i32),
        targets: Vec<Rect>,
        px: i32,
        py: i32,
    ) {
        let layout = self.current_layout();
        let view = self.viewport();
        let scroll = self.scroll.get();
        let (order, rects) = self.rects();
        let Some(&rect) = rects.get(from_index) else {
            return;
        };
        let board = Board {
            layout: &layout,
            view,
            scroll,
        };
        let (drop, preview) = drag_layout(&board, &order, &rects, from_index, px, py, grab);
        let size = (rect.w, rect.h);
        for (index, r) in preview.iter().enumerate() {
            let Some(id) = order.get(index).copied() else {
                continue;
            };
            if id == from {
                if let Some(tile) = self.tile_parts(id) {
                    self.place_dragged(
                        id,
                        &tile.outer,
                        Rect {
                            x: r.x,
                            y: r.y,
                            w: size.0,
                            h: size.1,
                        },
                    );
                }
            } else if targets.get(index).copied() != Some(*r)
                && let Some(tile) = self.tile_parts(id)
            {
                self.slide_to(id, &tile.outer, *r);
            }
        }
        self.show_drop_line(drop);
        let start_scroll = match &*self.drag.borrow() {
            Some(Drag::Tile { start_scroll, .. }) => *start_scroll,
            _ => (
                self.outer.hadjustment().value(),
                self.outer.vadjustment().value(),
            ),
        };
        *self.drag.borrow_mut() = Some(Drag::Tile {
            from,
            from_index,
            grab,
            press,
            targets: preview,
            start_scroll,
        });
    }

    fn end_drag(self: &Rc<Self>, gesture: &gtk::GestureDrag, dx: f64, dy: f64) {
        let drag = self.drag.borrow().clone();
        let Some(drag) = drag else {
            return;
        };
        match drag {
            Drag::Tile { press, .. } => {
                let (px, py) = pointer_in_fixed(&self.fixed, gesture.current_event().as_ref())
                    .map(|(x, y)| (x.round() as i32, y.round() as i32))
                    .unwrap_or((press.0 + dx.round() as i32, press.1 + dy.round() as i32));
                self.finish_tile_drag(px, py);
            }
            Drag::Width { shown, .. } => self.commit_widths(shown),
            Drag::Height {
                column, heights, ..
            } => self.commit_heights(column, heights),
        }
    }

    fn finish_tile_drag(self: &Rc<Self>, px: i32, py: i32) {
        let Some(Drag::Tile {
            from, start_scroll, ..
        }) = self.drag.borrow().clone()
        else {
            return;
        };
        self.set_bar_tooltips(true);
        let layout = self.current_layout();
        let view = self.viewport();
        let (order, rects) = self.rects();
        let drop = drop_at(&layout.columns, &order, &rects, from, px, py, view.gap_px());
        let accepted =
            drop.and_then(|d| apply_drop(&layout.columns, from, d).map(|next| (d, next)));
        let Some((drop, _next)) = accepted else {
            *self.drag.borrow_mut() = None;
            *self.preview.borrow_mut() = None;
            self.hide_drop_line();
            self.restore_scroll(start_scroll);
            self.restore_tiles();
            crate::log!("split", "drag ended with no drop; sliding everything back");
            return;
        };
        *self.drag.borrow_mut() = None;
        *self.preview.borrow_mut() = None;
        self.hide_drop_line();
        if let Some(process) = self.process.upgrade() {
            process.apply_tile_drop(self.window, from, drop);
        }
        crate::log!("split", "{from} dropped at {drop:?}");
    }

    fn restore_tiles(self: &Rc<Self>) {
        let (order, rects) = self.rects();
        for (index, id) in order.iter().enumerate() {
            if let (Some(rect), Some(tile)) = (rects.get(index), self.tile_parts(*id)) {
                self.slide_to(*id, &tile.outer, *rect);
            }
        }
        self.hide_drop_line();
    }

    fn cancel_drag(self: &Rc<Self>) -> bool {
        let drag = self.drag.borrow_mut().take();
        let Some(drag) = drag else {
            return false;
        };
        match drag {
            Drag::Tile { start_scroll, .. } => {
                *self.preview.borrow_mut() = None;
                self.set_bar_tooltips(true);
                self.restore_scroll(start_scroll);
                self.restore_tiles();
                self.menu_blocked.set(true);
                // The same right press must not open the context menu.
                let weak = self.menu_blocked.clone();
                glib::idle_add_local_once(move || weak.set(false));
                crate::log!("split", "tile drag cancelled; sliding everything back");
            }
            Drag::Width { shown, .. } => {
                // `take` already cleared the drag; the preview holds the
                // sizes so far.
                self.commit_widths(shown);
                crate::log!("split", "border drag cancelled; its sizes stay");
            }
            Drag::Height {
                column, heights, ..
            } => {
                self.commit_heights(column, heights);
                crate::log!("split", "border drag cancelled; its sizes stay");
            }
        }
        true
    }

    /// Write the dragged widths once, when the border drag ends. `shown` is
    /// the fallback when the preview never changed.
    fn commit_widths(self: &Rc<Self>, shown: Vec<i32>) {
        let widths = self
            .preview
            .borrow()
            .as_ref()
            .map(|preview| preview.widths.clone())
            .filter(|widths| widths.iter().all(|width| matches!(width, Width::Hand(_))))
            .unwrap_or_else(|| shown.into_iter().map(Width::Hand).collect());
        *self.drag.borrow_mut() = None;
        *self.preview.borrow_mut() = None;
        crate::log!("split", "column widths {widths:?}");
        if let Some(process) = self.process.upgrade() {
            process.set_column_widths(self.window, widths);
        }
    }

    fn commit_heights(self: &Rc<Self>, column: usize, heights: Vec<i32>) {
        let heights = self
            .preview
            .borrow()
            .as_ref()
            .and_then(|preview| match preview.heights.get(column) {
                Some(Heights::Hand(values)) => Some(values.clone()),
                _ => None,
            })
            .unwrap_or(heights);
        *self.drag.borrow_mut() = None;
        *self.preview.borrow_mut() = None;
        if let Some(process) = self.process.upgrade() {
            process.set_column_heights(self.window, column, Heights::Hand(heights));
        }
    }

    fn reset_border(self: &Rc<Self>, x: f64, y: f64) {
        let (order, rects) = self.rects();
        let view = self.viewport();
        let scroll = self.scroll.get();
        let slots = slots_of(&self.current_layout().columns, &order, &rects);
        match border_at(&slots, x.round() as i32, y.round() as i32, scroll, view) {
            Some(Border::Width(_)) => {
                let count = self.current_layout().columns.len();
                if let Some(process) = self.process.upgrade() {
                    process.set_column_widths(self.window, vec![Width::Default; count]);
                }
                crate::log!("split", "reset every column width to equal shares");
            }
            Some(Border::Heights { column, .. }) => {
                if let Some(process) = self.process.upgrade() {
                    process.set_column_heights(self.window, column, Heights::Default);
                }
                crate::log!("split", "reset column {column} to equal shares");
            }
            None => {}
        }
    }

    fn hover(self: &Rc<Self>, x: f64, y: f64) {
        let (order, rects) = self.rects();
        let view = self.viewport();
        let scroll = self.scroll.get();
        let slots = slots_of(&self.current_layout().columns, &order, &rects);
        let cursor = match border_at(&slots, x.round() as i32, y.round() as i32, scroll, view) {
            Some(Border::Width(_)) => Cursor::Width,
            Some(Border::Heights { .. }) => Cursor::Height,
            None => Cursor::None,
        };
        self.set_cursor(cursor);
    }

    fn set_cursor(&self, cursor: Cursor) {
        if self.cursor.get() == cursor {
            return;
        }
        self.cursor.set(cursor);
        self.fixed.set_cursor_from_name(cursor.name());
    }

    fn show_drop_line(&self, drop: Option<Drop>) {
        let (order, rects) = self.rects();
        let slots = slots_of(&self.current_layout().columns, &order, &rects);
        let view = self.viewport();
        let scroll = self.scroll.get();
        match drop.and_then(|d| drop_line(&slots, d, view, scroll)) {
            Some(rect) => {
                let last = self.fixed.last_child();
                self.line.insert_after(&self.fixed, last.as_ref());
                self.fixed.move_(&self.line, rect.x as f64, rect.y as f64);
                self.line.set_size_request(rect.w, rect.h);
                self.line.set_visible(true);
            }
            None => self.hide_drop_line(),
        }
    }

    fn hide_drop_line(&self) {
        self.line.set_visible(false);
    }

    fn popup_menu(self: &Rc<Self>, id: TabId) {
        let bar = {
            let tiles = self.tiles.borrow();
            tiles
                .iter()
                .find(|tile| tile.id == id)
                .map(|tile| tile.bar.clone())
        };
        let Some(bar) = bar else {
            return;
        };
        let popover = gtk::Popover::new();
        popover.set_parent(&bar);
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu.add_css_class("gl-menu");

        let weak = Rc::downgrade(self);
        menu_item(&popover, &menu, "Close", move || {
            if let Some(inner) = weak.upgrade()
                && let Some(process) = inner.process.upgrade()
            {
                process.focus_tab_and_dispatch(
                    inner.window,
                    id,
                    fm_core::command::Invocation::new("tab.close", Vec::new()),
                );
            }
        });
        let weak = Rc::downgrade(self);
        menu_item(&popover, &menu, "Open in New Window", move || {
            if let Some(inner) = weak.upgrade()
                && let Some(process) = inner.process.upgrade()
            {
                process.focus_tab_and_dispatch(
                    inner.window,
                    id,
                    fm_core::command::Invocation::new("tab.open-in-new-window", Vec::new()),
                );
            }
        });
        let weak = Rc::downgrade(self);
        menu_item(&popover, &menu, "Open in Own Tab", move || {
            if let Some(inner) = weak.upgrade()
                && let Some(process) = inner.process.upgrade()
                && let Some(window) = process.window_snapshot(inner.window)
                && window.group_of(id).is_some_and(|group| group.is_split())
            {
                process.focus_tab_and_dispatch(
                    inner.window,
                    id,
                    fm_core::command::Invocation::new("tab.open-in-own-tab", Vec::new()),
                );
            }
        });
        // P2bp, Text's tile menu: moves that can't apply are shown dimmed.
        let columns = self.model.borrow().columns.clone();
        let column = columns.iter().position(|tiles| tiles.contains(&id));
        let at_right_edge = column.is_some_and(|column| column + 1 == columns.len());
        let can = |direction: FocusDir| -> bool {
            let Some(column) = column else {
                return false;
            };
            match direction {
                FocusDir::Left => column
                    .checked_sub(1)
                    .and_then(|target| {
                        fm_core::workspace::move_to_column(&columns, id, Some(target))
                    })
                    .is_some(),
                FocusDir::Right => fm_core::workspace::move_to_column(
                    &columns,
                    id,
                    (column + 1 < columns.len()).then_some(column + 1),
                )
                .is_some(),
                FocusDir::Up => {
                    fm_core::workspace::move_within_column(&columns, id, true).is_some()
                }
                FocusDir::Down => {
                    fm_core::workspace::move_within_column(&columns, id, false).is_some()
                }
            }
        };
        for (label, command, direction) in [
            ("Move Left", "split.move-tile-left", FocusDir::Left),
            (
                if at_right_edge {
                    "Move to New Column"
                } else {
                    "Move Right"
                },
                "split.move-tile-right",
                FocusDir::Right,
            ),
            ("Move Up", "split.move-tile-up", FocusDir::Up),
            ("Move Down", "split.move-tile-down", FocusDir::Down),
        ] {
            let weak = Rc::downgrade(self);
            menu_item_enabled(&popover, &menu, label, can(direction), move || {
                if let Some(inner) = weak.upgrade()
                    && let Some(process) = inner.process.upgrade()
                {
                    process.focus_tab_and_dispatch(
                        inner.window,
                        id,
                        fm_core::command::Invocation::new(command, Vec::new()),
                    );
                }
            });
        }
        let weak = Rc::downgrade(self);
        menu_item(&popover, &menu, "Add Column", move || {
            if let Some(inner) = weak.upgrade()
                && let Some(process) = inner.process.upgrade()
            {
                process.focus_tab_and_dispatch(
                    inner.window,
                    id,
                    fm_core::command::Invocation::new("split.add-column", Vec::new()),
                );
            }
        });
        let weak = Rc::downgrade(self);
        menu_item(&popover, &menu, "Close Group", move || {
            if let Some(inner) = weak.upgrade()
                && let Some(process) = inner.process.upgrade()
                && let Some(window) = process.window_snapshot(inner.window)
                && let Some(group) = window.group_of(id)
                && let Some(index) = window.pill_index(group.id)
                && let Some(ui) = process.window(inner.window)
            {
                ui.confirm_and_close_group(index, group.tabs.len());
            }
        });

        popover.set_child(Some(&menu));
        popover.connect_closed(|popover| {
            if popover.parent().is_some() {
                popover.unparent();
            }
        });
        crate::popup::show(&popover);
    }
}

struct TileParts {
    outer: gtk::Box,
    frame: gtk::Box,
    grid_plane: gtk::Fixed,
    grid: gtk::ScrolledWindow,
}

/// One tile: an outlined frame holding its title bar (the folder name
/// centred, a ✕ at the right), a rule, then the grid (P2bo, from Gimbal
/// Text's `make_tile`).
fn tile_widget(
    name: &str,
    view: &Rc<FolderView>,
) -> (
    gtk::Box,
    gtk::Box,
    gtk::Fixed,
    gtk::ScrolledWindow,
    gtk::CenterBox,
    gtk::Label,
    gtk::Button,
) {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let clip = gtk::ScrolledWindow::new();
    clip.set_policy(gtk::PolicyType::External, gtk::PolicyType::External);
    clip.set_propagate_natural_width(false);
    clip.set_propagate_natural_height(false);
    clip.set_hexpand(true);
    clip.set_vexpand(true);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);

    let bar = gtk::CenterBox::new();
    bar.add_css_class("gl-tile-bar");
    bar.update_property(&[gtk::accessible::Property::Label(name)]);
    let title = gtk::Label::new(Some(name));
    title.set_ellipsize(pango::EllipsizeMode::End);
    bar.set_center_widget(Some(&title));
    let close = gtk::Button::new();
    close.add_css_class("gl-tile-close");
    close.set_valign(gtk::Align::Center);
    close.set_tooltip_text(Some("Close Tab"));
    close.update_property(&[gtk::accessible::Property::Label("Close Tab")]);
    close.set_child(Some(&gtk::Image::from_icon_name("window-close-symbolic")));
    bar.set_end_widget(Some(&close));
    let rule = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    rule.add_css_class("gl-tile-bar-rule");
    rule.set_can_target(false);

    let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    frame.add_css_class("gl-tile");
    frame.set_vexpand(true);
    frame.set_overflow(gtk::Overflow::Hidden);
    let grid = gtk::ScrolledWindow::new();
    grid.set_policy(gtk::PolicyType::External, gtk::PolicyType::External);
    grid.set_propagate_natural_width(false);
    grid.set_propagate_natural_height(false);
    grid.set_child(Some(view.widget()));
    let grid_plane = gtk::Fixed::new();
    grid_plane.set_hexpand(true);
    grid_plane.set_vexpand(true);
    // A stuck tile moves its grid up inside the plane; the plane clips it so
    // it never draws over the bar.
    grid_plane.set_overflow(gtk::Overflow::Hidden);
    grid_plane.put(&grid, 0.0, 0.0);
    frame.append(&bar);
    frame.append(&rule);
    frame.append(&grid_plane);
    content.append(&frame);
    clip.set_child(Some(&content));
    outer.append(&clip);
    (outer, frame, grid_plane, grid, bar, title, close)
}

fn attach_handlers(
    weak: Weak<Inner>,
    id: TabId,
    outer: &gtk::Box,
    bar: &gtk::CenterBox,
    close: &gtk::Button,
) {
    if let Some(inner) = weak.upgrade()
        && let Some(process) = inner.process.upgrade()
    {
        let weak_folder = weak.clone();
        dnd::attach_folder_target(
            bar,
            Rc::downgrade(&process),
            inner.window,
            Rc::new(move || {
                let inner = weak_folder.upgrade()?;
                let process = inner.process.upgrade()?;
                process.tab_folder(inner.window, id)
            }),
            None,
            None,
        );
        let spring = process.clone();
        let window = inner.window;
        dnd::spring_load(bar, Rc::new(move || spring.spring_focus_tab(window, id)));
    }

    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_click = weak.clone();
    click.connect_pressed(move |_, _, _, _| {
        if let Some(inner) = weak_click.upgrade()
            && let Some(process) = inner.process.upgrade()
        {
            process.focus_tab(inner.window, id);
            let view = inner
                .tiles
                .borrow()
                .iter()
                .find(|tile| tile.id == id)
                .map(|tile| tile.view.clone());
            if let Some(view) = view {
                view.grab_grid_focus();
            }
        }
    });
    outer.add_controller(click);

    let bar_click = gtk::GestureClick::new();
    bar_click.set_button(0);
    let weak_bar = weak.clone();
    bar_click.connect_pressed(move |gesture, _, _, _| {
        let Some(inner) = weak_bar.upgrade() else {
            return;
        };
        match gesture.current_button() {
            3 if inner.drag.borrow().is_none() && !inner.menu_blocked.get() => {
                inner.popup_menu(id);
            }
            1 => {
                if let Some(process) = inner.process.upgrade() {
                    process.focus_tab(inner.window, id);
                }
            }
            _ => {}
        }
    });
    bar.add_controller(bar_click);

    // Middle-click closes the tab, as on Gimbal Text's pane bar.
    let middle = gtk::GestureClick::new();
    middle.set_button(2);
    let weak_middle = weak.clone();
    middle.connect_released(move |_, _, _, _| {
        close_tab(&weak_middle, id);
    });
    bar.add_controller(middle);

    let weak_close = weak.clone();
    close.connect_clicked(move |_| close_tab(&weak_close, id));
}

fn close_tab(weak: &Weak<Inner>, id: TabId) {
    if let Some(inner) = weak.upgrade()
        && let Some(process) = inner.process.upgrade()
    {
        process.focus_tab_and_dispatch(
            inner.window,
            id,
            fm_core::command::Invocation::new("tab.close", Vec::new()),
        );
    }
}

fn menu_item(popover: &gtk::Popover, menu: &gtk::Box, text: &str, action: impl Fn() + 'static) {
    menu_item_enabled(popover, menu, text, true, action);
}

/// A menu row that is shown but dimmed when it can't apply.
fn menu_item_enabled(
    popover: &gtk::Popover,
    menu: &gtk::Box,
    text: &str,
    enabled: bool,
    action: impl Fn() + 'static,
) {
    let item = gtk::Button::new();
    item.set_sensitive(enabled);
    item.add_css_class("gl-menu-item");
    item.set_child(Some(
        &gtk::Label::builder()
            .label(text)
            .halign(gtk::Align::Start)
            .hexpand(true)
            .build(),
    ));
    let popover = popover.clone();
    item.connect_clicked(move |_| {
        popover.popdown();
        if popover.parent().is_some() {
            popover.unparent();
        }
        action();
    });
    menu.append(&item);
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::workspace::{
        columns_after_insert, columns_after_swap, columns_without, initial_columns,
    };

    const VIEW: (i32, i32) = (1200, 1400);
    /// The pane gap these tests use: 0.2.2's 24 px gutter. P2bp made the
    /// margin the same value (it was `GAP_2XL`).
    const GAP: u32 = 24;

    fn gap() -> i32 {
        GAP as i32
    }

    fn view() -> Viewport {
        view_at(VIEW.0, VIEW.1, 1.0)
    }

    fn view_at(w: i32, h: i32, scale: f64) -> Viewport {
        Viewport {
            w,
            h,
            scale,
            gap: GAP,
        }
    }

    fn view_h(h: i32) -> Viewport {
        view_at(VIEW.0, h, 1.0)
    }

    fn with(columns: &Columns, heights: &[Heights]) -> LayoutState {
        LayoutState {
            columns: columns.clone(),
            heights: heights.to_vec(),
            widths: vec![Width::Default; columns.len()],
        }
    }

    fn tab(raw: u64) -> TabId {
        TabId::from_raw(raw)
    }

    fn tabs(ids: &[u64]) -> Vec<TabId> {
        ids.iter().map(|raw| tab(*raw)).collect()
    }

    fn defaults() -> Vec<Heights> {
        vec![Heights::Default, Heights::Default]
    }

    fn state(columns: Columns) -> LayoutState {
        let heights = vec![Heights::Default; columns.len()];
        with(&columns, &heights)
    }

    fn order_of(columns: &Columns) -> Vec<TabId> {
        let mut order = flatten(columns);
        order.sort_unstable();
        order
    }

    fn slots(columns: &Columns, heights: &[Heights]) -> Vec<Vec<Rect>> {
        layout(&with(columns, heights), view())
    }

    fn rects_for(columns: &Columns) -> Vec<Rect> {
        let order = order_of(columns);
        let s = slots(columns, &defaults());
        rects_by_tile(&order, columns, &s)
    }

    #[test]
    fn tiles_fill_the_height_and_split_the_width() {
        let columns = initial_columns(&tabs(&[0, 1]));
        let s = slots(&columns, &defaults());
        assert_eq!(s[0][0].y, 0);
        assert_eq!(s[0][0].h, VIEW.1 - gap());
        assert_eq!(s[0][0].x, gap());
        assert_eq!(s[0][0].w, s[1][0].w);
        assert_eq!(s[1][0].x, s[0][0].x + s[0][0].w + gap());
        assert!(
            layout(&state(initial_columns(&tabs(&[]))), view_at(0, 800, 1.0))
                .iter()
                .all(Vec::is_empty)
        );
    }

    #[test]
    fn uneven_columns_make_their_tiles_taller() {
        let three = rects_for(&initial_columns(&tabs(&[0, 1, 2])));
        let avail = VIEW.1 - gap() - gap();
        assert_eq!(three[0].h, avail / 2);
        assert_eq!(three[1].h, VIEW.1 - gap());
        assert_eq!(three[2].y, three[0].h + gap());
        assert!(three[2].y + three[2].h >= VIEW.1 - gap() - 1);
        let four = rects_for(&initial_columns(&tabs(&[0, 1, 2, 3])));
        assert_eq!((four[0].h, four[1].h), (four[2].h, four[3].h));
        assert_eq!(four[2].y, four[3].y);
        let six = rects_for(&initial_columns(&tabs(&[0, 1, 2, 3, 4, 5])));
        let f = frame(VIEW.0, VIEW.1, 1.0, GAP);
        let half = (f.inner_h - f.gutter) / 2;
        assert_eq!(six[4].h, half);
        assert!(six[4].y + six[4].h > VIEW.1);
        assert!(six[5].y + six[5].h > VIEW.1);
        let frame_h = |r: Rect| r.h - tile_chrome(1.0);
        assert!(frame_h(three[1]) > frame_h(three[0]));
    }

    #[test]
    fn closing_from_either_column_leaves_the_other_taller() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let left_closed = columns_without(&four, tab(2));
        assert_eq!((left_closed[0].len(), left_closed[1].len()), (1, 2));
        let r = rects_for(&left_closed);
        assert_eq!(r[0].x, gap());
        assert!(r[0].h > r[1].h);
        let right_closed = columns_without(&four, tab(3));
        assert_eq!((right_closed[0].len(), right_closed[1].len()), (2, 1));
        let r = rects_for(&right_closed);
        assert!(r[1].h > r[0].h);
    }

    #[test]
    fn a_close_rebalances_two_or_more_apart() {
        let six = initial_columns(&tabs(&[0, 1, 2, 3, 4, 5]));
        let five = columns_without(&six, tab(5));
        assert_eq!(five, [tabs(&[0, 2, 4]), tabs(&[1, 3])]);
        let four = columns_without(&five, tab(3));
        assert_eq!((four[0].len(), four[1].len()), (2, 2));
        assert_eq!(four, [tabs(&[0, 2]), tabs(&[1, 4])]);
        let order = order_of(&four);
        let r = rects_for(&four);
        let moved = order.iter().position(|id| *id == tab(4)).unwrap();
        let partner = order.iter().position(|id| *id == tab(1)).unwrap();
        assert_eq!(r[moved].x, r[partner].x);
    }

    #[test]
    fn a_hand_made_layout_survives_a_close_that_leaves_one_gap() {
        let hand = vec![tabs(&[0, 1, 2]), tabs(&[3])];
        let after = columns_without(&hand, tab(2));
        assert_eq!(after, [tabs(&[0, 1]), tabs(&[3])]);
        assert_eq!((after[0].len(), after[1].len()), (2, 1));
    }

    #[test]
    fn closing_the_lone_tile_rebalances() {
        let hand = vec![tabs(&[0, 1, 2]), tabs(&[3])];
        let after = columns_without(&hand, tab(3));
        assert_eq!((after[0].len(), after[1].len()), (2, 1));
        assert_eq!(after, [tabs(&[0, 1]), tabs(&[2])]);
        let two = columns_without(&initial_columns(&tabs(&[0, 1, 2])), tab(1));
        assert_eq!(two, [tabs(&[0]), tabs(&[2])]);
        let r = rects_for(&two);
        assert_eq!(r[0].h, r[1].h);
    }

    #[test]
    fn dropping_on_a_tile_swaps_across_and_reorders_within() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let swapped = columns_after_swap(&four, tab(0), tab(1)).unwrap();
        assert_eq!(swapped, [tabs(&[1, 2]), tabs(&[0, 3])]);
        let r = rects_for(&swapped);
        assert!(r[0].x > r[1].x);
        assert_eq!(r[0].h, r[1].h);
        let reordered = columns_after_swap(&four, tab(0), tab(2)).unwrap();
        assert_eq!(reordered, [tabs(&[2, 0]), tabs(&[1, 3])]);
        assert!(rects_for(&reordered)[0].y > 0);
        let back = columns_after_swap(&four, tab(3), tab(1)).unwrap();
        assert_eq!(back, [tabs(&[0, 2]), tabs(&[3, 1])]);
        assert_eq!(columns_after_swap(&four, tab(2), tab(2)), None);
    }

    #[test]
    fn dropping_in_a_gap_inserts_and_the_column_gets_longer() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        assert_eq!(
            columns_after_insert(&four, tab(0), 0, 2).unwrap(),
            [tabs(&[2, 0]), tabs(&[1, 3])]
        );
        assert_eq!(columns_after_insert(&four, tab(0), 0, 1), None);
        let moved = columns_after_insert(&four, tab(0), 1, 2).unwrap();
        assert_eq!(moved, [tabs(&[2]), tabs(&[1, 3, 0])]);
        assert_eq!((moved[0].len(), moved[1].len()), (1, 3));
        let moved = columns_after_insert(&four, tab(3), 0, 2).unwrap();
        assert_eq!(moved, [tabs(&[0, 2, 3]), tabs(&[1])]);
        let tall = rects_for(&moved);
        assert!(tall[1].h > tall[0].h);
    }

    #[test]
    fn a_drop_never_empties_a_column() {
        let hand = vec![tabs(&[0, 1, 2]), tabs(&[3])];
        assert_eq!(columns_after_insert(&hand, tab(3), 0, 1), None);
        assert_eq!(
            apply_drop(&hand, tab(3), Drop::Insert { column: 0, row: 2 }),
            None
        );
        let two = vec![tabs(&[0, 1]), tabs(&[2])];
        assert!(columns_after_insert(&two, tab(0), 1, 1).is_some());
        let one = vec![tabs(&[0]), vec![]];
        assert!(columns_after_insert(&one, tab(0), 0, 1).is_none());
    }

    #[test]
    fn the_drop_zone_is_the_gap_plus_a_fifth_on_each_side() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let rects = rects_for(&four);
        let order = order_of(&four);
        let s = slots_of(&four, &order, &rects);
        let band = s[0][0].h / 5;
        let other = s[1][0];
        assert_eq!(
            drop_at(
                &four,
                &order,
                &rects,
                tab(0),
                other.x + 10,
                other.y + other.h / 2,
                gap()
            ),
            Some(Drop::Swap(tab(1)))
        );
        let gap_y = s[0][1].y - gap() / 2;
        assert_eq!(
            drop_at(
                &four,
                &order,
                &rects,
                tab(0),
                s[0][0].x + 10,
                gap_y - band + 1,
                gap()
            ),
            Some(Drop::Insert { column: 0, row: 1 })
        );
        assert_eq!(
            drop_at(
                &four,
                &order,
                &rects,
                tab(0),
                s[0][0].x + 10,
                gap_y - band - 1,
                gap()
            ),
            None
        );
        let last = s[0][1];
        assert_eq!(
            drop_at(
                &four,
                &order,
                &rects,
                tab(0),
                last.x + 10,
                last.y + last.h + 2,
                gap()
            ),
            Some(Drop::Insert { column: 0, row: 2 })
        );
        let lower = s[0][1];
        assert_eq!(
            drop_at(
                &four,
                &order,
                &rects,
                tab(0),
                lower.x + 10,
                lower.y + lower.h / 2,
                gap()
            ),
            Some(Drop::Swap(tab(2)))
        );
        // P2bp: a gutter, the left margin and past the last column are new
        // columns.
        let gutter = s[0][0].x + s[0][0].w + gap() / 2;
        assert_eq!(
            drop_at(&four, &order, &rects, tab(0), gutter, 300, gap()),
            Some(Drop::NewColumn { at: 1 })
        );
        assert_eq!(
            drop_at(&four, &order, &rects, tab(0), s[0][0].x - 2, 300, gap()),
            Some(Drop::NewColumn { at: 0 })
        );
        let right = s[1][0].x + s[1][0].w;
        assert_eq!(
            drop_at(&four, &order, &rects, tab(0), right + 2, 300, gap()),
            Some(Drop::NewColumn { at: 2 })
        );
    }

    #[test]
    fn the_drop_line_spans_the_gap() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let rects = rects_for(&four);
        let order = order_of(&four);
        let s = slots_of(&four, &order, &rects);
        let line = drop_line(&s, Drop::Insert { column: 0, row: 1 }, view(), 0).unwrap();
        assert_eq!(line.x, s[0][0].x);
        assert_eq!(line.w, s[0][0].w);
        assert_eq!(line.h, scaled(LINE_THIN, 1.0));
        assert!(line.y + line.h / 2 < s[0][1].y);
        assert!(line.y > s[0][0].y + s[0][0].h - gap());
        assert_eq!(drop_line(&s, Drop::Swap(tab(1)), view(), 0), None);
        // A new column's line runs down the gutter, from the scroll down the
        // visible height.
        let column = drop_line(&s, Drop::NewColumn { at: 1 }, view(), 300).unwrap();
        assert_eq!(column.w, scaled(LINE_THIN, 1.0));
        assert!(column.x > s[0][0].x + s[0][0].w && column.x < s[1][0].x);
        assert_eq!(column.y, 300);
        assert_eq!(column.h, view().frame().inner_h);
        let edge = drop_line(&s, Drop::NewColumn { at: 2 }, view(), 0).unwrap();
        assert!(edge.x > s[1][0].x + s[1][0].w);
    }

    #[test]
    fn dragging_down_grows_the_tile_above_and_moves_the_rest_down() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let before = slots(&columns, &defaults());
        let above = before[0][0].h;
        let below = before[0][1].h;
        let f = frame(VIEW.0, VIEW.1, 1.0, GAP);
        let pushed = heights_after_push(
            &[above, below],
            1,
            200,
            min_slot_height(1.0),
            f.inner_h,
            f.gutter,
        );
        assert_eq!(pushed.stored, vec![above + 200, below]);
        assert_eq!(pushed.shown, pushed.stored);
        let after = slots(&columns, &[Heights::Hand(pushed.stored), Heights::Default]);
        assert_eq!(after[0][0].h, above + 200);
        assert_eq!(after[0][1].h, below);
        assert_eq!(after[0][1].y, before[0][1].y + 200);
    }

    #[test]
    fn dragging_up_shrinks_to_the_minimum_and_moves_the_rest_up() {
        let columns = vec![tabs(&[0, 1, 2]), tabs(&[3])];
        let before = slots(&columns, &defaults());
        let f = frame(VIEW.0, VIEW.1, 1.0, GAP);
        let heights = default_heights(3, f.inner_h, f.gutter, 0, 1.0);
        let pushed = heights_after_push(
            &heights,
            1,
            -10_000,
            min_slot_height(1.0),
            f.inner_h,
            f.gutter,
        );
        assert_eq!(pushed.stored[0], min_slot_height(1.0));
        assert_eq!(&pushed.stored[1..], &heights[1..]);
        let filled = f.inner_h - (pushed.stored[0] + heights[1]) - 2 * f.gutter;
        assert_eq!(pushed.shown[2], filled.max(heights[2]));
        let after = slots(&columns, &[Heights::Hand(pushed.stored), Heights::Default]);
        let shrink = heights[0] - min_slot_height(1.0);
        assert_eq!(after[0][1].y, before[0][1].y - shrink);
        assert_eq!(after[0][1].h, before[0][1].h);
        assert_eq!(after[0][2].y + after[0][2].h, f.inner_h);
    }

    #[test]
    fn the_last_tile_fills_a_column_shorter_than_the_view() {
        let columns = vec![tabs(&[0, 1]), tabs(&[2])];
        let heights = vec![Heights::Hand(vec![300, 300]), Heights::Default];
        let s = slots(&columns, &heights);
        let f = frame(VIEW.0, VIEW.1, 1.0, GAP);
        assert_eq!(s[0][0].h, 300);
        assert_eq!(s[0][1].h, f.inner_h - f.gutter - 300);
        assert_eq!(s[0][1].y + s[0][1].h, f.inner_h);
        assert_eq!(
            fill_last(&[300, 300], f.inner_h, f.gutter),
            vec![300, f.inner_h - f.gutter - 300]
        );
        assert_eq!(fill_last(&[900, 900], f.inner_h, f.gutter), vec![900, 900]);
    }

    #[test]
    fn hand_heights_keep_their_design_px_through_resizes_and_scale_changes() {
        let columns = vec![tabs(&[0, 1, 2]), tabs(&[3])];
        let heights = vec![Heights::Hand(vec![500, 300, 200]), Heights::Default];
        let at = |view_h: i32, scale: f64| {
            layout(&with(&columns, &heights), view_at(1200, view_h, scale))
        };
        let short = at(800, 1.0);
        let tall = at(1200, 1.0);
        for s in [&short, &tall] {
            assert_eq!((s[0][0].h, s[0][1].h), (500, 300));
        }
        let half = at(800, 0.5);
        assert_eq!((half[0][0].h, half[0][1].h), (250, 150));
        let f = frame(1200, 800, 0.5, GAP);
        assert_eq!(half[0][2].h, f.inner_h - 2 * f.gutter - 250 - 150);
    }

    #[test]
    fn a_reset_returns_to_the_equal_default() {
        let columns = vec![tabs(&[0, 1]), tabs(&[2, 3])];
        let hand = vec![Heights::Hand(vec![700, 200]), Heights::Default];
        let dragged = layout(&with(&columns, &hand), view());
        assert_ne!(dragged[0][0].h, dragged[0][1].h);
        let reset = layout(&with(&columns, &defaults()), view());
        assert_eq!(reset[0][0].h, reset[0][1].h);
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let swapped = columns_after_swap(&four, tab(0), tab(1)).unwrap();
        assert_eq!(heights_after_change(&four, &hand, &swapped)[0], hand[0]);
        let moved = columns_after_insert(&four, tab(0), 1, 2).unwrap();
        let after = heights_after_change(&four, &hand, &moved);
        assert_eq!(after[0], Heights::Default);
        assert_eq!(after[1], Heights::Default);
    }

    #[test]
    fn a_column_that_grows_past_the_view_stops_being_pinned() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let before = slots(&columns, &defaults());
        assert!(column_fits(&before[0], view_h(VIEW.1)));
        assert!(column_fits(&before[1], view_h(VIEW.1)));
        let f = frame(VIEW.0, VIEW.1, 1.0, GAP);
        let heights = default_heights(2, f.inner_h, f.gutter, 0, 1.0);
        let pushed =
            heights_after_push(&heights, 1, 800, min_slot_height(1.0), f.inner_h, f.gutter);
        let after = slots(&columns, &[Heights::Hand(pushed.stored), Heights::Default]);
        assert!(!column_fits(&after[0], view_h(VIEW.1)));
        assert!(column_fits(&after[1], view_h(VIEW.1)));
        assert_eq!(column_offsets(&after, view_h(VIEW.1), 90), [0, 90]);
    }

    #[test]
    fn a_column_border_drag_changes_its_left_column_and_pushes_the_rest() {
        let min_w = min_column_width(1.0);
        assert_eq!(min_w, scaled(TILE_MIN_W, 1.0));
        let shown = vec![500, 600, 700];
        assert_eq!(widths_after_drag(&shown, 1, 120, 392), vec![500, 720, 700]);
        assert_eq!(
            widths_after_drag(&shown, 0, -9999, 392),
            vec![392, 600, 700]
        );
        assert_eq!(widths_after_drag(&shown, 5, 50, 392), shown);
        // Drawn: hand widths are kept and push the columns after them right.
        let columns = vec![tabs(&[0]), tabs(&[1]), tabs(&[2])];
        let mut state = state(columns);
        state.widths = vec![Width::Hand(720), Width::Hand(600), Width::Hand(700)];
        let s = layout(&state, view_at(3000, 900, 1.0));
        assert_eq!(s[0][0].w, 720);
        assert_eq!(s[1][0].x, gap() + 720 + gap());
        assert_eq!(s[2][0].x, s[1][0].x + 600 + gap());
    }

    #[test]
    fn default_columns_share_the_width_until_the_minimum_then_scroll() {
        // From gimbal-text 65131ff `default_columns_share_if_they_fit...`.
        let three = state(vec![tabs(&[0]), tabs(&[1]), tabs(&[2])]);
        let wide = view_at(2000, 1000, 1.0);
        let s = layout(&three, wide);
        assert_eq!(s[2][0].x + s[2][0].w, 2000 - gap());
        assert_eq!(body_size(&s, wide).0, 2000);
        let each: Vec<i32> = s.iter().map(|column| column[0].w).collect();
        assert!(each.iter().all(|w| (w - each[0]).abs() <= 1), "{each:?}");
        let narrow = view_at(1000, 800, 1.0);
        let s = layout(&three, narrow);
        assert!(
            s.iter()
                .all(|column| column[0].w == scaled(TILE_MIN_W, 1.0))
        );
        let body = body_size(&s, narrow).0;
        assert_eq!(body, 3 * scaled(TILE_MIN_W, 1.0) + 4 * gap());
        assert!(body > 1000);
        // A hand width keeps its value; defaults share the rest.
        let mut hand = three.clone();
        hand.widths[0] = Width::Hand(800);
        let s = layout(&hand, wide);
        assert_eq!(s[0][0].w, 800);
        assert_eq!(s[1][0].w + s[2][0].w, 2000 - 4 * gap() - 800);
        // A hand width below the minimum draws at the minimum.
        hand.widths[0] = Width::Hand(10);
        assert_eq!(layout(&hand, wide)[0][0].w, scaled(TILE_MIN_W, 1.0));
    }

    #[test]
    fn five_columns_pin_and_scroll_each_column_on_its_own() {
        let columns = vec![
            tabs(&[0, 1, 2]),
            tabs(&[3]),
            tabs(&[4, 5, 6, 7]),
            tabs(&[8, 9]),
            tabs(&[10]),
        ];
        let s = slots(&columns, &vec![Heights::Default; 5]);
        assert_eq!(s.len(), 5);
        let fits: Vec<bool> = s.iter().map(|column| column_fits(column, view())).collect();
        assert_eq!(fits, vec![false, true, false, true, true]);
        assert_eq!(column_offsets(&s, view(), 250), vec![0, 250, 0, 250, 250]);
    }

    #[test]
    fn the_pane_gap_sets_the_gutter_and_the_margin() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        for gap in [0u32, 16, 48] {
            let view = Viewport { gap, ..view() };
            let s = layout(&state(columns.clone()), view);
            let g = gap as i32;
            assert_eq!(s[0][0].x, g, "gap {gap}");
            assert_eq!(s[1][0].x - (s[0][0].x + s[0][0].w), g, "gap {gap}");
            assert_eq!(s[0][1].y - (s[0][0].y + s[0][0].h), g, "gap {gap}");
            assert_eq!(s[1][1].y + s[1][1].h, VIEW.1 - g, "gap {gap}");
            assert_eq!(s[1][0].x + s[1][0].w, VIEW.0 - g, "gap {gap}");
        }
    }

    #[test]
    fn at_a_zero_gap_both_borders_have_a_grab_band_on_the_shared_line() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let view = Viewport { gap: 0, ..view() };
        let s = layout(&state(columns), view);
        let line_x = s[0][0].x + s[0][0].w;
        assert_eq!(line_x, s[1][0].x);
        let band = scaled(GAP_S, 1.0);
        for x in line_x - band / 2..line_x + band / 2 {
            assert_eq!(
                border_at(&s, x, 200, 0, view),
                Some(Border::Width(0)),
                "x {x}"
            );
        }
        assert_eq!(border_at(&s, line_x - band, 200, 0, view), None);
        let line_y = s[0][0].y + s[0][0].h;
        assert_eq!(line_y, s[0][1].y);
        let x = s[0][0].x + 20;
        for y in line_y - band / 2..line_y + band / 2 {
            assert_eq!(
                border_at(&s, x, y, 0, view),
                Some(Border::Heights { column: 0, row: 1 }),
                "y {y}"
            );
        }
    }

    #[test]
    fn every_column_border_is_found_by_its_left_column() {
        let columns = vec![tabs(&[0]), tabs(&[1]), tabs(&[2])];
        let wide = view_at(2400, 900, 1.0);
        let s = layout(&state(columns), wide);
        for column in 0..2 {
            let x = s[column][0].x + s[column][0].w + gap() / 2;
            assert_eq!(border_at(&s, x, 100, 0, wide), Some(Border::Width(column)));
        }
        let past = s[2][0].x + s[2][0].w + gap() / 2;
        assert_eq!(border_at(&s, past, 100, 0, wide), None);
    }

    #[test]
    fn rects_never_overlap() {
        let overlap = |a: Rect, b: Rect| {
            a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
        };
        let ids = [0, 1, 2, 3, 4, 5];
        let mut cases = vec![];
        for n in 2..=6 {
            cases.push(initial_columns(&tabs(&ids[..n])));
        }
        for n in 3..=6 {
            let columns = initial_columns(&tabs(&ids[..n]));
            for from in 0..n {
                for to in 0..n {
                    if let Some(next) =
                        columns_after_swap(&columns, tab(from as u64), tab(to as u64))
                    {
                        cases.push(next);
                    }
                }
                for column in 0..2 {
                    for row in 0..=columns[column].len() {
                        if let Some(next) =
                            columns_after_insert(&columns, tab(from as u64), column, row)
                        {
                            cases.push(next);
                        }
                    }
                }
            }
            for tile in 0..n {
                cases.push(columns_without(&columns, tab(tile as u64)));
            }
        }
        for columns in cases {
            let rects = rects_for(&columns);
            for i in 0..rects.len() {
                for j in i + 1..rects.len() {
                    assert!(
                        !overlap(rects[i], rects[j]),
                        "tiles {i} and {j} overlap: {:?} {:?}",
                        rects[i],
                        rects[j]
                    );
                }
            }
        }
    }

    #[test]
    fn hit_test() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let rects = rects_for(&columns);
        let order = order_of(&columns);
        let s = slots_of(&columns, &order, &rects);
        assert!(s[0][0].contains(100, 100));
        assert!(s[1][0].contains(900, 100));
        assert!(s[0][1].contains(100, 900));
        assert!(s[1][1].contains(900, 900));
        let gutter = s[0][0].x + s[0][0].w + gap() / 2;
        assert!(!s[0][0].contains(gutter, 100));
        assert!(!s[1][0].contains(gutter, 100));
        assert_eq!(
            drop_at(&columns, &order, &rects, tab(0), gutter, 100, gap()),
            Some(Drop::NewColumn { at: 1 })
        );
        assert_eq!(
            drop_at(&columns, &order, &rects, tab(0), -5, 100, gap()),
            Some(Drop::NewColumn { at: 0 })
        );
    }

    #[test]
    fn which_tile_a_click_focuses() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let rects = rects_for(&columns);
        let order = order_of(&columns);
        let left = rects[order.iter().position(|id| *id == tab(0)).unwrap()];
        let right = rects[order.iter().position(|id| *id == tab(1)).unwrap()];
        assert_eq!(
            tile_at(&order, &rects, left.x + 10, left.y + left.h / 2),
            Some(tab(0))
        );
        assert_eq!(
            tile_at(&order, &rects, right.x + 10, right.y + right.h / 2),
            Some(tab(1))
        );
        let gutter = left.x + left.w + gap() / 2;
        assert_eq!(tile_at(&order, &rects, gutter, left.y + 10), None);
    }

    #[test]
    fn border_hit_test_covers_the_gap_but_not_the_bar() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let rects = rects_for(&columns);
        let order = order_of(&columns);
        let s = slots_of(&columns, &order, &rects);
        let gap = gap();
        let x = s[0][0].x + s[0][0].w + gap / 2;
        assert_eq!(border_at(&s, x, 40, 0, view()), Some(Border::Width(0)));
        let edge = s[0][0].x + 5;
        let top = s[0][0].y + s[0][0].h;
        let bottom = s[0][1].y;
        assert_eq!(bottom - top, gap);
        for y in top..bottom {
            assert_eq!(
                border_at(&s, edge, y, 0, view()),
                Some(Border::Heights { column: 0, row: 1 }),
                "y {y} in the strip"
            );
        }
        // The lower tile's bar starts at its slot top and is never a border.
        let lower = s[0][1];
        let bar = bar_rect(lower, 0, VIEW.1, 1.0);
        assert_eq!(bar.y, lower.y);
        for y in bar.y..bar.y + bar.h {
            assert_eq!(border_at(&s, edge, y, 0, view()), None, "bar y {y}");
            assert_eq!(border_at(&s, lower.x + lower.w / 2, y, 0, view()), None);
        }
        assert_eq!(
            border_at(&s, lower.x + lower.w / 2, top + 1, 0, view()),
            Some(Border::Heights { column: 0, row: 1 })
        );
        assert_eq!(border_at(&s, edge, 100, 0, view()), None);
        let top = s[1][0].y + s[1][0].h;
        let bottom = s[1][1].y;
        for y in top..bottom {
            assert_eq!(
                border_at(&s, s[1][0].x + 5, y, 0, view()),
                Some(Border::Heights { column: 1, row: 1 }),
                "right y {y}"
            );
        }
        assert_eq!(border_at(&s, s[1][0].x + 5, bottom, 0, view()), None);
    }

    #[test]
    fn a_short_column_is_pinned_and_a_tall_one_scrolls() {
        let four_one = vec![tabs(&[0, 1, 2, 3]), tabs(&[4])];
        let s = layout(&with(&four_one, &defaults()), view());
        assert_eq!(column_offsets(&s, view_h(VIEW.1), 90), [0, 90]);
        assert!(!column_fits(&s[0], view_h(VIEW.1)));
        assert!(column_fits(&s[1], view_h(VIEW.1)));
        let three_three = initial_columns(&tabs(&[0, 1, 2, 3, 4, 5]));
        let s = layout(&with(&three_three, &defaults()), view());
        assert_eq!(column_offsets(&s, view_h(VIEW.1), 90), [0, 0]);
        let two_one = vec![tabs(&[0, 1]), tabs(&[2])];
        let s = layout(&with(&two_one, &defaults()), view());
        assert_eq!(column_offsets(&s, view_h(VIEW.1), 0), [0, 0]);
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let tall = layout(&with(&four, &defaults()), view_h(1400));
        let short = layout(&with(&four, &defaults()), view_h(100));
        assert!(column_fits(&tall[0], view_h(1400)));
        assert!(!column_fits(&short[0], view_h(100)));
        assert_eq!(column_offsets(&short, view_h(100), 30), [0, 0]);
    }

    #[test]
    fn a_hand_drag_reaches_the_minimum_below_the_half_floor() {
        let four_one = vec![tabs(&[0, 1, 2, 3]), tabs(&[4])];
        let s = slots(&four_one, &defaults());
        let f = frame(VIEW.0, VIEW.1, 1.0, GAP);
        let half = half_floor(5, &f);
        assert_eq!(s[0][0].h, half);
        let min = min_slot_height(1.0);
        assert!(min < half);
        let heights = default_heights(4, f.inner_h, f.gutter, half, 1.0);
        let pushed = heights_after_push(&heights, 1, -10_000, min, f.inner_h, f.gutter);
        assert_eq!(pushed.stored[0], min);
        assert_eq!(&pushed.stored[1..], &[half, half, half]);
        let hand = slots(&four_one, &[Heights::Hand(pushed.stored), Heights::Default]);
        assert_eq!(hand[0][0].h, min);
        assert_eq!(hand[0][1].h, half);
    }

    #[test]
    fn a_stuck_tiles_strip_follows_its_frame_top() {
        let s = [
            vec![
                Rect {
                    x: 40,
                    y: 100,
                    w: 300,
                    h: 700,
                },
                Rect {
                    x: 40,
                    y: 824,
                    w: 300,
                    h: 700,
                },
            ],
            vec![],
        ];
        // The lower tile is stuck: its frame top (and bar) hold y 900.
        for y in 800..900 {
            assert_eq!(
                border_at(&s, 45, y, 900, view()),
                Some(Border::Heights { column: 0, row: 1 }),
                "y {y} in the stuck strip"
            );
        }
        assert_eq!(border_at(&s, 45, 900, 900, view()), None);
        assert_eq!(border_at(&s, 200, 920, 900, view()), None);
    }

    #[test]
    fn bar_hit_test() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let rects = rects_for(&columns);
        let order = order_of(&columns);
        let r = rects[0];
        let bh = tile_bar_height(1.0);
        // The whole width of the bar, edge to edge.
        for x in [r.x, r.x + 10, r.x + r.w / 2, r.x + r.w - 1] {
            assert_eq!(
                bar_at(&order, &rects, x, r.y + 10, 0, VIEW.1, 1.0),
                Some(tab(0)),
                "x {x}"
            );
        }
        assert_eq!(
            bar_at(&order, &rects, r.x + r.w / 2, r.y + bh - 1, 0, VIEW.1, 1.0),
            Some(tab(0))
        );
        // The grid under the bar and the gutter beside it are not the bar.
        assert_eq!(
            bar_at(&order, &rects, r.x + r.w / 2, r.y + bh, 0, VIEW.1, 1.0),
            None
        );
        assert_eq!(
            bar_at(&order, &rects, r.x + r.w, r.y + 10, 0, VIEW.1, 1.0),
            None
        );
        assert_eq!(
            bar_at(&order, &rects, r.x + r.w / 2, r.y + 200, 0, VIEW.1, 1.0),
            None
        );
    }

    fn sticky_slot() -> Rect {
        Rect {
            x: 40,
            y: 100,
            w: 300,
            h: 700,
        }
    }

    fn stuck_at(scroll: i32) -> Stuck {
        stuck_geometry(sticky_slot(), scroll, VIEW.1, min_frame_height(1.0))
    }

    #[test]
    fn the_minimum_tile_is_the_bar_the_rule_and_one_grid_row() {
        assert_eq!(tile_chrome(1.0), 36 + 3 * 2);
        assert_eq!(min_slot_height(1.0), 36 + 6 + 144);
        assert_eq!(min_frame_height(1.0), min_slot_height(1.0));
        assert_eq!(grid_size(sticky_slot(), 1.0), (296, 700 - 42));
        // Every tile gains the pill band minus the bar and its rule.
        assert_eq!(
            scaled(CONTROL_H, 1.0) + scaled(GAP_S, 1.0) - tile_bar_height(1.0) - 2,
            20
        );
    }

    #[test]
    fn a_visible_slot_leaves_its_bar_at_the_slot_top() {
        let slot = sticky_slot();
        for scroll in [0, 40, 100] {
            let g = stuck_at(scroll);
            assert_eq!(g.frame, slot, "scroll {scroll}");
            assert_eq!(g.content_offset, 0);
            assert_eq!(frame_top(slot, scroll, VIEW.1, 1.0), 0);
            assert_eq!(bar_rect(slot, scroll, VIEW.1, 1.0).y, 100);
        }
    }

    #[test]
    fn a_slot_top_above_the_view_sticks_the_frame_top_and_bar() {
        let slot = sticky_slot();
        let g = stuck_at(200);
        assert_eq!(g.frame.y, 200);
        assert_eq!(g.frame.y + g.frame.h, 800);
        assert_eq!(g.frame.h, 600);
        assert_eq!(g.content_offset, 100);
        assert_eq!(bar_rect(slot, 200, VIEW.1, 1.0).y, 200);
        let g = stuck_at(500);
        assert_eq!((g.frame.y, g.frame.h), (500, 300));
        assert_eq!(g.content_offset, 400);
    }

    #[test]
    fn the_frame_shrinks_to_its_minimum_then_scrolls_off() {
        let minimum = min_frame_height(1.0);
        let at = stuck_at(800 - minimum);
        assert_eq!(at.frame.y, 800 - minimum);
        assert_eq!(at.frame.h, minimum);
        assert_eq!(at.content_offset, 700 - minimum);
        let past = stuck_at(700);
        assert_eq!(past, at);
        assert_eq!(past.frame.y - 700, -minimum + 100);
        let gone = stuck_at(800);
        assert_eq!(gone, at);
        assert_eq!(gone.frame.y + gone.frame.h - 800, 0);
        assert_eq!(
            bar_rect(sticky_slot(), 800, VIEW.1, 1.0).y,
            800 - minimum,
            "the bar leaves with the frame"
        );
    }

    #[test]
    fn a_pinned_column_never_moves_its_bars() {
        let columns = vec![tabs(&[0, 1, 2, 3]), tabs(&[4])];
        let mut slots = layout(&with(&columns, &defaults()), view());
        offset_slots(&mut slots, view_h(VIEW.1), 300);
        let pinned = slots[1][0];
        let g = stuck_geometry(pinned, 300, VIEW.1, min_frame_height(1.0));
        assert_eq!(g.frame, pinned);
        assert_eq!(g.content_offset, 0);
        assert_eq!(bar_rect(pinned, 300, VIEW.1, 1.0).y, pinned.y);
        assert_eq!(bar_rect(slots[0][0], 300, VIEW.1, 1.0).y, 300);
    }

    #[test]
    fn drag_follows_the_pointer_and_previews_the_drop() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let state = state(columns.clone());
        let rects = rects_for(&columns);
        let order = order_of(&columns);
        let s = slots_of(&columns, &order, &rects);
        let other = s[1][0];
        let view = view();
        let index = order.iter().position(|id| *id == tab(0)).unwrap();
        let board = Board {
            layout: &state,
            view,
            scroll: 0,
        };
        let (drop, preview) = drag_layout(
            &board,
            &order,
            &rects,
            index,
            other.x + 10,
            other.y + 10,
            (0, 0),
        );
        assert_eq!(drop, Some(Drop::Swap(tab(1))));
        assert_eq!(
            preview[index],
            Rect {
                x: other.x + 10,
                y: other.y + 10,
                ..rects[index]
            }
        );
        let next = columns_after_swap(&columns, tab(0), tab(1)).unwrap();
        let final_rects = rects_for(&next);
        for id in [tab(1), tab(2), tab(3)] {
            let i = order.iter().position(|candidate| *candidate == id).unwrap();
            assert_eq!(preview[i], final_rects[id.raw() as usize], "tile {id}");
        }
        // A gutter is a new column now; the other tiles stay where they are
        // while it is only previewed by the drop line.
        let gutter = s[0][0].x + s[0][0].w + gap() / 2;
        let (drop, preview) = drag_layout(&board, &order, &rects, index, gutter, 40, (0, 0));
        assert_eq!(drop, Some(Drop::NewColumn { at: 1 }));
        for index in 0..rects.len() {
            if order[index] != tab(0) {
                assert_eq!(preview[index], rects[index]);
            }
        }
    }

    #[test]
    fn a_drag_respects_the_grab_offset() {
        let columns = initial_columns(&tabs(&[0, 1, 2, 3]));
        let state = state(columns.clone());
        let rects = rects_for(&columns);
        let order = order_of(&columns);
        let view = view();
        let index = order.iter().position(|id| *id == tab(0)).unwrap();
        let board = Board {
            layout: &state,
            view,
            scroll: 0,
        };
        let (_, preview) = drag_layout(&board, &order, &rects, index, 900, 700, (30, 20));
        assert_eq!(
            preview[index],
            Rect {
                x: 870,
                y: 680,
                ..rects[index]
            }
        );
    }

    #[test]
    fn the_model_layout_converts_to_tile_rects_at_scale() {
        let model = SplitLayout {
            columns: vec![tabs(&[0, 2]), tabs(&[1, 3])],
            heights: vec![Heights::Hand(vec![800, 600]), Heights::Default],
            widths: vec![Width::Hand(900), Width::Default],
        };
        let state = LayoutState::from_layout(&model);
        let view = view_at(1600, 1000, 0.75);
        let mut slots = layout(&state, view);
        offset_slots(&mut slots, view, 0);
        let order = order_of(&state.columns);
        let rects = rects_by_tile(&order, &state.columns, &slots);
        let f = view.frame();
        let left = scaled(900.0, 0.75);
        assert_eq!(rects[0].x, f.inset);
        assert_eq!(rects[1].x, f.inset + left + f.gutter);
        assert_eq!(rects[0].w, left);
        assert_eq!(rects[1].w, f.inner_w - f.gutter - left);
        assert_eq!(rects[0].h, scaled(800.0, 0.75));
        assert_eq!(rects[2].h, scaled(600.0, 0.75).max(tile_chrome(0.75) + 1));
        assert_eq!(rects[1].h, rects[3].h);
    }

    #[test]
    fn the_state_keeps_the_model_widths() {
        let model = SplitLayout {
            columns: vec![tabs(&[0]), tabs(&[1]), tabs(&[2])],
            heights: vec![Heights::Default; 3],
            widths: vec![Width::Hand(700), Width::Default, Width::Hand(500)],
        };
        let state = LayoutState::from_layout(&model);
        assert_eq!(state.widths, model.widths);
        assert_eq!(state.columns.len(), 3);
    }
}
