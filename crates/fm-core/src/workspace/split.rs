// SPDX-License-Identifier: GPL-3.0-or-later
// From gimbal-text 65131ff: crates/gt-core/src/workspace/split.rs
//! The split view's pure rules, for any number of columns (P2bp).
//!
//! Gimbal Text generalised Gimbal Files' two-column rules (gimbal-files
//! 7a56702, ported from the spike's `look-body/split.rs`) to n columns in its
//! M2c1, keeping them free of GTK so they could come back here unchanged.
//! Nothing here knows about pixels or GTK: it decides which [`TabId`]s each
//! column holds, which heights and widths a column remembers, where a dragged
//! tile may land, and how a strip or tile selection changes.

use super::TabId;

/// The columns, left first, each top to bottom. A split has two or more
/// columns while it has two or more tiles.
pub type Columns = Vec<Vec<TabId>>;

/// One column's remembered slot heights.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Heights {
    /// Equal shares of the visible height. The UI works out the pixels.
    #[default]
    Default,
    /// Hand-set heights in unscaled design pixels, one per tile in the
    /// column, top to bottom. The UI scales them.
    Hand(Vec<i32>),
}

/// One column's width.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Width {
    /// Equal shares of the width the columns fit in.
    #[default]
    Default,
    /// A hand-set width in unscaled design pixels.
    Hand(i32),
}

/// Where a tile drag would land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drop {
    /// On a tile: across columns the two swap slots, within a column it
    /// reorders (the dragged tile takes the target's row).
    Swap(TabId),
    /// Into a gap: the tile becomes row `row` of `column`.
    Insert { column: usize, row: usize },
    /// A new column at `at` (0..=the column count after removal) holding the
    /// dropped tile.
    NewColumn { at: usize },
}

/// A strip or tile selection: the selected flags and the Shift anchor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub selected: Vec<bool>,
    pub anchor: usize,
}

impl Selection {
    pub fn new(len: usize) -> Self {
        Self {
            selected: vec![false; len],
            anchor: 0,
        }
    }

    pub fn any(&self) -> bool {
        self.selected.iter().any(|value| *value)
    }
}

/// The column indexes with the fewest and most tiles. Ties go to the
/// leftmost for the shortest and the rightmost for the longest, the same way
/// [`add_to_shorter`] and Gimbal Files' add-column pick.
fn extremes(columns: &Columns) -> Option<(usize, usize)> {
    let mut shortest: Option<usize> = None;
    let mut longest: Option<usize> = None;
    for (index, column) in columns.iter().enumerate() {
        match shortest {
            Some(best) if columns[best].len() <= column.len() => {}
            _ => shortest = Some(index),
        }
        match longest {
            Some(best) if columns[best].len() > column.len() => {}
            _ => longest = Some(index),
        }
    }
    Some((shortest?, longest?))
}

/// New tiles go to the shortest column (the leftmost on a tie), so the first
/// distribution is 2 = 1+1, 3 = 2+1, 4 = 2+2, 5 = 3+2, 6 = 3+3, and so on.
pub fn add_to_shorter(columns: &mut Columns, tab: TabId) -> usize {
    if columns.is_empty() {
        columns.push(Vec::new());
    }
    let mut column = 0;
    for (index, candidate) in columns.iter().enumerate() {
        if candidate.len() < columns[column].len() {
            column = index;
        }
    }
    columns[column].push(tab);
    column
}

/// The initial distribution of `tabs` by [`add_to_shorter`], starting from
/// two columns when there are two or more tiles. A one-tab group is a normal
/// pill and keeps a single, one-tile column.
pub fn initial_columns(tabs: &[TabId]) -> Columns {
    if tabs.is_empty() {
        return Vec::new();
    }
    if tabs.len() == 1 {
        return vec![tabs.to_vec()];
    }
    let mut columns = vec![Vec::new(), Vec::new()];
    for tab in tabs {
        add_to_shorter(&mut columns, *tab);
    }
    columns
}

/// The column counts, left first.
pub fn column_counts(columns: &Columns) -> Vec<usize> {
    columns.iter().map(Vec::len).collect()
}

/// Remove the empty columns, then keep the two-column floor: a split with two
/// or more tiles always has two or more columns, so a lone long column gives
/// its bottom tile to a new second column.
fn enforce_floor(columns: &mut Columns) {
    columns.retain(|column| !column.is_empty());
    let total: usize = columns.iter().map(Vec::len).sum();
    if total >= 2
        && columns.len() < 2
        && let Some(only) = columns.first_mut()
    {
        let last = only.pop().expect("the column has every remaining tile");
        columns.push(vec![last]);
    }
}

/// Remove `tab` and keep every column populated, with Gimbal Files' rules
/// generalised to n columns:
///
/// 1. if a close empties a column, the column is removed and the others keep
///    their order; if that leaves one column with two or more tiles, its
///    bottom tile moves into a new second column;
/// 2. if the columns end two or more tiles apart, the longest column's bottom
///    tile moves to the shortest, repeatedly, until the longest is no more
///    than one tile ahead;
/// 3. a layout made by hand is left alone otherwise: 3 + 1 stays 3 + 1 through
///    a close that only leaves one tile between the columns.
pub fn columns_without(columns: &Columns, tab: TabId) -> Columns {
    let mut out = columns.clone();
    for column in &mut out {
        column.retain(|id| *id != tab);
    }
    enforce_floor(&mut out);

    while let Some((short, long)) = extremes(&out) {
        if out.len() < 2 || out[long].len().abs_diff(out[short].len()) < 2 {
            break;
        }
        if out[long].len() < 2 {
            break;
        }
        let moved = out[long].pop().expect("the longer column has two or more");
        out[short].push(moved);
    }

    enforce_floor(&mut out);
    out
}

/// The columns after dropping the tile `from` on the tile `to`.
pub fn columns_after_swap(columns: &Columns, from: TabId, to: TabId) -> Option<Columns> {
    if from == to {
        return None;
    }

    let locate = |tile: TabId| {
        columns.iter().enumerate().find_map(|(column, tiles)| {
            tiles
                .iter()
                .position(|id| *id == tile)
                .map(|row| (column, row))
        })
    };

    let (from_column, from_row) = locate(from)?;
    let (to_column, to_row) = locate(to)?;
    let mut out = columns.clone();
    if from_column == to_column {
        out[from_column].remove(from_row);
        let row = to_row.min(out[from_column].len());
        out[from_column].insert(row, from);
    } else {
        out[from_column][from_row] = to;
        out[to_column][to_row] = from;
    }
    Some(out)
}

/// The columns after inserting the tile `from` at `row` (0..=len) of
/// `column`. Refused (`None`) when the move would leave a column empty while
/// two or more tiles exist, or when it changes nothing.
pub fn columns_after_insert(
    columns: &Columns,
    from: TabId,
    column: usize,
    row: usize,
) -> Option<Columns> {
    if column >= columns.len() {
        return None;
    }

    let total: usize = columns.iter().map(Vec::len).sum();
    let from_column = columns.iter().position(|tiles| tiles.contains(&from))?;
    let pos = columns[from_column].iter().position(|id| *id == from)?;
    if from_column != column && columns[from_column].len() == 1 && total >= 2 {
        return None;
    }

    let mut out = columns.clone();
    out[from_column].remove(pos);

    let mut row = row;
    if from_column == column && pos < row {
        row -= 1;
    }
    let row = row.min(out[column].len());
    out[column].insert(row, from);

    let empty = out.iter().any(Vec::is_empty);
    if empty && total >= 2 {
        return None;
    }
    if out == *columns {
        return None;
    }
    Some(out)
}

/// The columns after the tile `from` becomes a new column at `at`. Refused
/// when the move would empty its old column while two or more tiles remain,
/// or when it changes nothing.
pub fn columns_after_new_column(columns: &Columns, from: TabId, at: usize) -> Option<Columns> {
    let total: usize = columns.iter().map(Vec::len).sum();
    let from_column = columns.iter().position(|tiles| tiles.contains(&from))?;
    let pos = columns[from_column].iter().position(|id| *id == from)?;
    if columns[from_column].len() == 1 && total >= 2 && columns.len() == 1 {
        return None;
    }

    let mut out = columns.clone();
    out[from_column].remove(pos);
    let mut at = at.min(out.len());
    if out[from_column].is_empty() {
        out.remove(from_column);
        if from_column < at {
            at -= 1;
        }
    }
    if out.iter().any(Vec::is_empty) {
        return None;
    }
    out.insert(at, vec![from]);
    enforce_floor(&mut out);
    if out == *columns {
        return None;
    }
    Some(out)
}

/// The columns after `drop`; `None` means the drop is refused and the tile
/// slides back.
pub fn apply_drop(columns: &Columns, from: TabId, drop: Drop) -> Option<Columns> {
    match drop {
        Drop::Swap(to) => columns_after_swap(columns, from, to),
        Drop::Insert { column, row } => columns_after_insert(columns, from, column, row),
        Drop::NewColumn { at } => columns_after_new_column(columns, from, at),
    }
}

/// What `split.add-column` should do: take a tile from the longest column, or
/// ask the UI to make a new tab (at home in Gimbal Files).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddColumn {
    Take(TabId),
    NewTab,
}

/// The add-column rule: take the bottom tile of the column with the most
/// tiles (the rightmost on a tie) if that column has two or more; otherwise
/// every column has one tile and the new column needs a new tab.
pub fn add_column_plan(columns: &Columns) -> AddColumn {
    let Some((_, long)) = extremes(columns) else {
        return AddColumn::NewTab;
    };
    if columns[long].len() >= 2 {
        let bottom = *columns[long]
            .last()
            .expect("the longest column has two or more");
        AddColumn::Take(bottom)
    } else {
        AddColumn::NewTab
    }
}

/// Add a column at the right end holding `tile`: a tile moved out of its old
/// column, or a brand-new tab. Widths go back to `Default`; heights are the
/// old ones plus a default column.
pub fn add_column(columns: &Columns, tile: TabId) -> Columns {
    let mut out = columns.clone();
    if let Some((from, _)) = out
        .iter()
        .enumerate()
        .find_map(|(c, tiles)| tiles.iter().position(|id| *id == tile).map(|row| (c, row)))
    {
        out[from].retain(|id| *id != tile);
    }
    if out.is_empty() {
        out.push(Vec::new());
    }
    out.push(vec![tile]);
    enforce_floor(&mut out);
    out
}

/// Move `tab` to the bottom of column `to`. At the right edge the caller
/// passes `None` and a new column is appended.
pub fn move_to_column(columns: &Columns, tab: TabId, to: Option<usize>) -> Option<Columns> {
    let total: usize = columns.iter().map(Vec::len).sum();
    let from = columns.iter().position(|tiles| tiles.contains(&tab))?;
    let mut out = columns.clone();
    out[from].retain(|id| *id != tab);
    match to {
        Some(mut target) => {
            if out[from].is_empty() {
                if total <= 1 {
                    return None;
                }
                out.remove(from);
                if from < target {
                    target -= 1;
                }
            }
            let target = target.min(out.len().saturating_sub(1));
            out.get_mut(target)?.push(tab);
        }
        None => {
            if out[from].is_empty() {
                out.remove(from);
            }
            out.push(vec![tab]);
        }
    }
    if out.iter().any(Vec::is_empty) {
        return None;
    }
    enforce_floor(&mut out);
    if out == *columns {
        return None;
    }
    Some(out)
}

/// Swap `tab` with its neighbour above (`up`) or below in its column.
pub fn move_within_column(columns: &Columns, tab: TabId, up: bool) -> Option<Columns> {
    let (column, row) = columns
        .iter()
        .enumerate()
        .find_map(|(c, tiles)| tiles.iter().position(|id| *id == tab).map(|row| (c, row)))?;
    let target = if up { row.checked_sub(1)? } else { row + 1 };
    if target >= columns[column].len() {
        return None;
    }
    let mut out = columns.clone();
    out[column].swap(row, target);
    Some(out)
}

/// A push changes just the size on the near side of a border.
pub fn push_size(size: i32, delta: i32, minimum: i32) -> i32 {
    size.saturating_add(delta).max(minimum)
}

/// Row sizes belong to slots. Swaps and in-column reorders keep them;
/// a column that gains or loses a tile returns to the default.
pub fn heights_after_change(
    old_columns: &Columns,
    old_heights: &[Heights],
    new_columns: &Columns,
) -> Vec<Heights> {
    new_columns
        .iter()
        .enumerate()
        .map(|(index, new)| {
            if old_columns.len() == new_columns.len() && old_columns[index].len() == new.len() {
                old_heights.get(index).cloned().unwrap_or_default()
            } else {
                old_columns
                    .iter()
                    .position(|old| old == new)
                    .and_then(|old| old_heights.get(old).cloned())
                    .unwrap_or_default()
            }
        })
        .collect()
}

/// A close can remove a column and rebalance its neighbour without changing
/// the number of columns. Only columns with their full membership keep sizes.
pub(super) fn heights_after_close(
    old_columns: &Columns,
    old_heights: &[Heights],
    new_columns: &Columns,
) -> Vec<Heights> {
    new_columns
        .iter()
        .map(|new| {
            old_columns
                .iter()
                .position(|old| old == new)
                .and_then(|old| old_heights.get(old).cloned())
                .unwrap_or_default()
        })
        .collect()
}

/// The new widths after the columns change. Like heights, an added or removed
/// column resets every width; an unchanged column count keeps the widths.
pub fn widths_after_change(old_count: usize, old: &[Width], new_columns: &Columns) -> Vec<Width> {
    if old_count != new_columns.len() {
        return vec![Width::Default; new_columns.len()];
    }
    (0..new_columns.len())
        .map(|column| old.get(column).copied().unwrap_or(Width::Default))
        .collect()
}

/// The spike's selection rules: a plain click clears the selection and moves
/// the anchor, Ctrl toggles one flag without moving the anchor, and Shift
/// selects the range from the anchor to the clicked slot.
pub fn selection_after(state: &Selection, slot: usize, ctrl: bool, shift: bool) -> Selection {
    let mut next = state.clone();
    if slot >= next.selected.len() {
        return next;
    }

    if ctrl {
        next.selected[slot] = !next.selected[slot];
    } else if shift {
        let (from, to) = (state.anchor.min(slot), state.anchor.max(slot));
        next.selected.fill(false);
        for selected in next.selected.iter_mut().take(to + 1).skip(from) {
            *selected = true;
        }
    } else {
        next.selected.fill(false);
        next.anchor = slot;
    }

    next
}

/// The tile one step in `direction` from `focus`, following the columns.
/// Left and right move to the neighbouring column at the nearest row; up and
/// down stay in the column. `None` at an edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusDir {
    Left,
    Right,
    Up,
    Down,
}

pub fn neighbour(columns: &Columns, focus: TabId, dir: FocusDir) -> Option<TabId> {
    let (column, row) = columns
        .iter()
        .enumerate()
        .find_map(|(c, tiles)| tiles.iter().position(|id| *id == focus).map(|row| (c, row)))?;
    match dir {
        FocusDir::Up => columns[column].get(row.checked_sub(1)?).copied(),
        FocusDir::Down => columns[column].get(row + 1).copied(),
        FocusDir::Left | FocusDir::Right => {
            let target = if dir == FocusDir::Left {
                column.checked_sub(1)?
            } else {
                column + 1
            };
            let tiles = columns.get(target)?;
            let row = row.min(tiles.len().checked_sub(1)?);
            tiles.get(row).copied()
        }
    }
}

/// The previous or next tile in reading order: column by column, left to
/// right, and top to bottom within a column. The walk wraps at both ends.
pub fn reading_order(columns: &Columns, focus: TabId, forward: bool) -> Option<TabId> {
    let order: Vec<TabId> = columns.iter().flatten().copied().collect();
    let index = order.iter().position(|id| *id == focus)?;
    let next = if forward {
        (index + 1) % order.len()
    } else {
        (index + order.len() - 1) % order.len()
    };
    order.get(next).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(raw: u64) -> TabId {
        TabId::from_raw(raw)
    }

    fn tabs(ids: &[u64]) -> Vec<TabId> {
        ids.iter().map(|raw| tab(*raw)).collect()
    }

    #[test]
    fn initial_columns_start_with_two_and_fill_the_shorter() {
        assert_eq!(initial_columns(&[]), Vec::<Vec<TabId>>::new());
        assert_eq!(initial_columns(&tabs(&[0])), vec![tabs(&[0])]);
        assert_eq!(
            initial_columns(&tabs(&[0, 1])),
            vec![tabs(&[0]), tabs(&[1])]
        );
        assert_eq!(
            initial_columns(&tabs(&[0, 1, 2])),
            vec![tabs(&[0, 2]), tabs(&[1])]
        );
        assert_eq!(
            initial_columns(&tabs(&[0, 1, 2, 3, 4, 5])),
            vec![tabs(&[0, 2, 4]), tabs(&[1, 3, 5])]
        );

        let mut columns = vec![tabs(&[0]), tabs(&[1, 2])];
        assert_eq!(add_to_shorter(&mut columns, tab(3)), 0);
        assert_eq!(columns, vec![tabs(&[0, 3]), tabs(&[1, 2])]);

        let mut columns = vec![tabs(&[0, 1]), tabs(&[2])];
        assert_eq!(add_to_shorter(&mut columns, tab(3)), 1);
        assert_eq!(columns, vec![tabs(&[0, 1]), tabs(&[2, 3])]);
    }

    #[test]
    fn a_close_rebalances_two_or_more_apart() {
        let six = initial_columns(&tabs(&[0, 1, 2, 3, 4, 5]));
        assert_eq!(column_counts(&six), vec![3, 3]);

        let five = columns_without(&six, tab(5));
        assert_eq!(five, vec![tabs(&[0, 2, 4]), tabs(&[1, 3])]);

        let four = columns_without(&five, tab(3));
        assert_eq!(column_counts(&four), vec![2, 2]);
        assert_eq!(four, vec![tabs(&[0, 2]), tabs(&[1, 4])]);
    }

    #[test]
    fn a_close_rebalances_across_three_columns() {
        let three = vec![tabs(&[0, 1, 2]), tabs(&[3, 4]), tabs(&[5, 6])];
        let after = columns_without(&three, tab(6));
        // 3 + 2 + 1: the longest gives its bottom tile to the shortest.
        assert_eq!(after, vec![tabs(&[0, 1]), tabs(&[3, 4]), tabs(&[5, 2])]);
    }

    #[test]
    fn a_close_rebalances_across_five_columns() {
        let five = vec![
            tabs(&[0, 1, 2]),
            tabs(&[3, 4]),
            tabs(&[5, 6]),
            tabs(&[7]),
            tabs(&[8]),
        ];
        let after = columns_without(&five, tab(0));
        assert_eq!(
            after,
            vec![
                tabs(&[1, 2]),
                tabs(&[3, 4]),
                tabs(&[5, 6]),
                tabs(&[7]),
                tabs(&[8])
            ]
        );
        // Not two apart anywhere, so the hand layout survives a close from
        // the longest column.
        let after = columns_without(&after, tab(8));
        assert_eq!(
            after,
            vec![tabs(&[1, 2]), tabs(&[3, 4]), tabs(&[5, 6]), tabs(&[7])]
        );
    }

    #[test]
    fn a_hand_made_three_plus_one_survives_a_close_from_the_long_column() {
        let hand = vec![tabs(&[0, 1, 2]), tabs(&[3])];
        let after = columns_without(&hand, tab(2));
        assert_eq!(after, vec![tabs(&[0, 1]), tabs(&[3])]);
        assert_eq!(column_counts(&after), vec![2, 1]);
    }

    #[test]
    fn closing_the_lone_tile_rebalances() {
        let hand = vec![tabs(&[0, 1, 2]), tabs(&[3])];
        let after = columns_without(&hand, tab(3));
        assert_eq!(after, vec![tabs(&[0, 1]), tabs(&[2])]);

        let two = columns_without(&initial_columns(&tabs(&[0, 1, 2])), tab(1));
        assert_eq!(two, vec![tabs(&[0]), tabs(&[2])]);
    }

    #[test]
    fn an_emptied_column_is_removed() {
        let three = vec![tabs(&[0]), tabs(&[1]), tabs(&[2])];
        let after = columns_without(&three, tab(1));
        assert_eq!(after, vec![tabs(&[0]), tabs(&[2])]);

        let four = vec![tabs(&[0, 1]), tabs(&[2]), tabs(&[3])];
        let after = columns_without(&four, tab(2));
        assert_eq!(after, vec![tabs(&[0, 1]), tabs(&[3])]);
    }

    #[test]
    fn the_two_column_floor_splits_a_lone_long_column() {
        let two = vec![tabs(&[0]), tabs(&[1])];
        let after = columns_without(&two, tab(1));
        assert_eq!(after, vec![tabs(&[0])]);

        // Two tiles left in one column: the bottom tile becomes a second
        // column rather than staying as a one-column split.
        let three = vec![tabs(&[0, 1]), tabs(&[2])];
        let after = columns_without(&three, tab(2));
        assert_eq!(after, vec![tabs(&[0]), tabs(&[1])]);
    }

    #[test]
    fn dropping_on_a_tile_swaps_across_and_reorders_within() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        assert_eq!(
            columns_after_swap(&four, tab(0), tab(1)).unwrap(),
            vec![tabs(&[1, 2]), tabs(&[0, 3])]
        );
        assert_eq!(
            columns_after_swap(&four, tab(0), tab(2)).unwrap(),
            vec![tabs(&[2, 0]), tabs(&[1, 3])]
        );
        assert_eq!(columns_after_swap(&four, tab(2), tab(2)), None);
    }

    #[test]
    fn dropping_in_a_gap_inserts_and_the_column_gets_longer() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        assert_eq!(
            columns_after_insert(&four, tab(0), 0, 2).unwrap(),
            vec![tabs(&[2, 0]), tabs(&[1, 3])]
        );
        assert_eq!(columns_after_insert(&four, tab(0), 0, 1), None);

        let moved = columns_after_insert(&four, tab(0), 1, 2).unwrap();
        assert_eq!(moved, vec![tabs(&[2]), tabs(&[1, 3, 0])]);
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
    }

    #[test]
    fn a_new_column_takes_the_dropped_tile_and_keeps_the_rest() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let after = columns_after_new_column(&four, tab(0), 2).unwrap();
        assert_eq!(after, vec![tabs(&[2]), tabs(&[1, 3]), tabs(&[0])]);

        let after = columns_after_new_column(&four, tab(3), 0).unwrap();
        assert_eq!(after, vec![tabs(&[3]), tabs(&[0, 2]), tabs(&[1])]);
    }

    #[test]
    fn add_column_takes_the_longest_columns_bottom_tile() {
        let four = vec![tabs(&[0, 1]), tabs(&[2]), tabs(&[3])];
        assert_eq!(add_column_plan(&four), AddColumn::Take(tab(1)));
        let after = add_column(&four, tab(1));
        assert_eq!(after, vec![tabs(&[0]), tabs(&[2]), tabs(&[3]), tabs(&[1])]);
    }

    #[test]
    fn add_column_with_all_singles_needs_a_new_tab() {
        let three = vec![tabs(&[0]), tabs(&[1]), tabs(&[2])];
        assert_eq!(add_column_plan(&three), AddColumn::NewTab);
        let after = add_column(&three, tab(3));
        assert_eq!(after, vec![tabs(&[0]), tabs(&[1]), tabs(&[2]), tabs(&[3])]);
    }

    #[test]
    fn moving_left_and_right_moves_to_the_bottom() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let after = move_to_column(&four, tab(0), Some(1)).unwrap();
        assert_eq!(after, vec![tabs(&[2]), tabs(&[1, 3, 0])]);

        let after = move_to_column(&four, tab(3), Some(0)).unwrap();
        assert_eq!(after, vec![tabs(&[0, 2, 3]), tabs(&[1])]);
    }

    #[test]
    fn moving_right_at_the_edge_makes_a_new_column() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let after = move_to_column(&four, tab(3), None).unwrap();
        assert_eq!(after, vec![tabs(&[0, 2]), tabs(&[1]), tabs(&[3])]);

        let two = vec![tabs(&[0]), tabs(&[1])];
        assert_eq!(move_to_column(&two, tab(1), None), None);
    }

    #[test]
    fn moving_up_and_down_reorders_within_a_column() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        assert_eq!(
            move_within_column(&four, tab(2), true).unwrap(),
            vec![tabs(&[2, 0]), tabs(&[1, 3])]
        );
        assert_eq!(
            move_within_column(&four, tab(0), false).unwrap(),
            vec![tabs(&[2, 0]), tabs(&[1, 3])]
        );
        assert_eq!(move_within_column(&four, tab(0), true), None);
        assert_eq!(move_within_column(&four, tab(3), false), None);
    }

    #[test]
    fn heights_reset_when_a_column_changes_length() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let hand = vec![Heights::Hand(vec![700, 300]), Heights::Hand(vec![500, 500])];
        let swapped = columns_after_swap(&four, tab(0), tab(1)).unwrap();
        let kept = heights_after_change(&four, &hand, &swapped);
        assert_eq!(kept, hand);

        let moved = columns_after_new_column(&four, tab(0), 2).unwrap();
        let reset = heights_after_change(&four, &hand, &moved);
        assert_eq!(
            reset,
            vec![Heights::Default, hand[1].clone(), Heights::Default]
        );
    }

    #[test]
    fn a_push_grows_and_shrinks_only_the_side_with_the_border() {
        for (size, floor) in [(320, 122), (820, 576)] {
            assert_eq!(push_size(size, 70, floor), size + 70);
            assert_eq!(push_size(size, -30, floor), size - 30);
            assert_eq!(push_size(size, -1000, floor), floor);
        }
    }

    #[test]
    fn add_and_close_reset_the_affected_column_and_keep_the_others() {
        let old = vec![tabs(&[1, 2]), tabs(&[3]), tabs(&[4, 5])];
        let heights = vec![
            Heights::Hand(vec![250, 180]),
            Heights::Hand(vec![600]),
            Heights::Hand(vec![170, 400]),
        ];
        let mut added = old.clone();
        add_to_shorter(&mut added, tab(6));
        assert_eq!(
            heights_after_change(&old, &heights, &added),
            [heights[0].clone(), Heights::Default, heights[2].clone()]
        );
        let closed = columns_without(&old, tab(3));
        assert_eq!(
            heights_after_close(&old, &heights, &closed),
            [heights[0].clone(), heights[2].clone()]
        );
        assert_eq!(
            heights_after_close(&old, &heights, &columns_without(&old, tab(5))),
            [heights[0].clone(), heights[1].clone(), Heights::Default]
        );
    }

    #[test]
    fn widths_reset_when_a_column_is_added() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        let widths = vec![Width::Hand(600), Width::Hand(600)];
        let after = add_column(&four, tab(0));
        let reset = widths_after_change(widths.len(), &widths, &after);
        assert_eq!(reset, vec![Width::Default; 3]);
    }

    #[test]
    fn focus_moves_between_columns_and_rows() {
        let four = initial_columns(&tabs(&[0, 1, 2, 3]));
        assert_eq!(neighbour(&four, tab(0), FocusDir::Right), Some(tab(1)));
        assert_eq!(neighbour(&four, tab(1), FocusDir::Left), Some(tab(0)));
        assert_eq!(neighbour(&four, tab(3), FocusDir::Left), Some(tab(2)));
        assert_eq!(neighbour(&four, tab(0), FocusDir::Down), Some(tab(2)));
        assert_eq!(neighbour(&four, tab(2), FocusDir::Up), Some(tab(0)));
        assert_eq!(neighbour(&four, tab(0), FocusDir::Left), None);
        assert_eq!(neighbour(&four, tab(3), FocusDir::Down), None);
    }

    #[test]
    fn reading_order_walks_uneven_columns_and_wraps() {
        let columns = vec![tabs(&[0, 1, 2]), tabs(&[3, 4]), tabs(&[5])];
        let order = [tab(0), tab(1), tab(2), tab(3), tab(4), tab(5)];
        for (index, focused) in order.iter().enumerate() {
            let next = order[(index + 1) % order.len()];
            let previous = order[(index + order.len() - 1) % order.len()];
            assert_eq!(reading_order(&columns, *focused, true), Some(next));
            assert_eq!(reading_order(&columns, *focused, false), Some(previous));
        }
        assert_eq!(
            reading_order(&columns, order[0], false),
            Some(order[order.len() - 1]),
            "previous wraps to the last tile"
        );
        assert_eq!(
            reading_order(&columns, order[order.len() - 1], true),
            Some(order[0]),
            "next wraps to the first tile"
        );
        assert_eq!(reading_order(&columns, tab(99), true), None);
    }

    #[test]
    fn plain_click_clears_and_moves_the_anchor() {
        let mut state = Selection::new(4);
        state.selected = vec![true, true, true, true];
        state.anchor = 1;

        let next = selection_after(&state, 2, false, false);
        assert_eq!(next.selected, [false, false, false, false]);
        assert_eq!(next.anchor, 2);
    }

    #[test]
    fn ctrl_click_toggles_without_moving_the_anchor() {
        let mut state = Selection::new(4);
        state.anchor = 0;

        let added = selection_after(&state, 2, true, false);
        assert_eq!(added.selected, [false, false, true, false]);
        assert_eq!(added.anchor, 0);

        let removed = selection_after(&added, 2, true, false);
        assert_eq!(removed.selected, [false, false, false, false]);
        assert_eq!(removed.anchor, 0);
    }

    #[test]
    fn shift_click_selects_the_range_from_the_anchor() {
        let mut state = Selection::new(5);
        state = selection_after(&state, 0, false, false);
        let range = selection_after(&state, 3, false, true);
        assert_eq!(range.selected, [true, true, true, true, false]);
        assert_eq!(range.anchor, 0);

        let back = selection_after(&range, 1, false, true);
        assert_eq!(back.selected, [true, true, false, false, false]);
        assert_eq!(back.anchor, 0);
    }

    #[test]
    fn a_slot_past_the_end_changes_nothing() {
        let mut state = Selection::new(2);
        state.selected = vec![true, false];
        assert_eq!(selection_after(&state, 9, false, false), state);
    }
}
