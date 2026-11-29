// SPDX-License-Identifier: GPL-3.0-or-later
//! The list presentation's pure pieces: cell text, and which sort a header
//! click asks for.
//!
//! The list shares the grid's `DirectoryList`, filter, sorter and
//! `MultiSelection`; `view.rs` owns those and the `ColumnView`. Keeping the
//! formatting here lets every cell rule be tested without a display.

use fm_core::config::{SortBy, SortOrder, SortRule};
use gtk::{gio, glib};

/// What the Size cell shows. A file shows `glib::format_size`; a folder shows
/// the cached folder-size walk's total when one has completed, and an em dash
/// otherwise (the list never starts a walk of its own).
pub fn size_text(is_dir: bool, cached_folder_bytes: Option<u64>, file_bytes: i64) -> String {
    if is_dir {
        return cached_folder_bytes
            .map(glib::format_size)
            .map(|size| size.to_string())
            .unwrap_or_else(|| "—".to_string());
    }
    if file_bytes < 0 {
        return "—".to_string();
    }
    glib::format_size(file_bytes as u64).to_string()
}

/// What the Type cell shows: folders say "Folder", files use GIO's readable
/// content-type description.
pub fn type_text(is_dir: bool, content_type: Option<&str>) -> String {
    if is_dir {
        return "Folder".to_string();
    }
    let Some(content_type) = content_type.filter(|kind| !kind.is_empty()) else {
        return "File".to_string();
    };
    let description = gio::content_type_get_description(content_type);
    if description.is_empty() {
        content_type.to_string()
    } else {
        description.to_string()
    }
}

/// A local date and time, or an em dash when the filesystem has no value.
/// Modified uses the Properties dialog's formatter; Created shows the same
/// shape and the dash the brief asks for.
pub fn date_text(seconds: Option<i64>) -> String {
    match seconds {
        Some(_) => fm_core::properties::date_text(seconds),
        None => "—".to_string(),
    }
}

/// The rule a header click asks for: the clicked column, flipped when it is
/// already the sorted one, and ascending when the sort moves to a new column.
pub fn header_sort(rule: SortRule, by: SortBy) -> SortRule {
    SortRule {
        by,
        order: if rule.by == by {
            match rule.order {
                SortOrder::Ascending => SortOrder::Descending,
                SortOrder::Descending => SortOrder::Ascending,
            }
        } else {
            SortOrder::Ascending
        },
        folders_first: rule.folders_first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::config::{SortBy, SortOrder};

    fn rule(by: SortBy, order: SortOrder) -> SortRule {
        SortRule {
            by,
            order,
            folders_first: true,
        }
    }

    #[test]
    fn sizes_use_glib_and_leave_folders_unknown_until_a_walk_finishes() {
        assert_eq!(size_text(false, None, 0), "0 bytes");
        assert_eq!(size_text(false, None, 1536), "1.5\u{a0}kB");
        assert_eq!(size_text(false, None, -1), "—");
        assert_eq!(size_text(true, None, 4096), "—");
        assert_eq!(size_text(true, Some(2_000_000), 4096), "2.0\u{a0}MB");
    }

    #[test]
    fn type_text_is_readable_and_folders_say_folder() {
        assert_eq!(type_text(true, Some("inode/directory")), "Folder");
        assert_eq!(type_text(false, Some("application/pdf")), "PDF document");
        assert_eq!(type_text(false, None), "File");
        assert_eq!(type_text(false, Some("")), "File");
    }

    #[test]
    fn dates_are_local_and_a_missing_value_is_a_dash() {
        assert_eq!(date_text(None), "—");
        assert_eq!(
            date_text(Some(1_700_000_000)),
            fm_core::properties::date_text(Some(1_700_000_000))
        );
        assert!(!date_text(Some(1_700_000_000)).is_empty());
    }

    #[test]
    fn a_header_click_flips_its_own_column_and_starts_another_ascending() {
        let name = rule(SortBy::Name, SortOrder::Ascending);
        assert_eq!(header_sort(name, SortBy::Name).order, SortOrder::Descending);
        let flipped = header_sort(name, SortBy::Name);
        assert_eq!(
            header_sort(flipped, SortBy::Name).order,
            SortOrder::Ascending
        );
        let size = header_sort(name, SortBy::Size);
        assert_eq!(size.by, SortBy::Size);
        assert_eq!(size.order, SortOrder::Ascending);
        assert!(size.folders_first, "folders-first survives the change");
        assert_eq!(header_sort(size, SortBy::Created).by, SortBy::Created);
    }
}
