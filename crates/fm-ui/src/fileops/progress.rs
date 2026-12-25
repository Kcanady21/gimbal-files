// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure progress, summary and failure-detail text.
//!
//! The progress row, the status line and the failure dialog all read from
//! these functions, so their wording and the half-second rule are unit-tested
//! without a display.

use std::path::Path;
use std::time::Duration;

use fm_core::fileops::{Action, ItemOutcome, Plan, Progress, Report, Request};

/// How long a finished operation's summary owns the status line.
pub const SUMMARY_MS: u64 = 4000;

/// The row only appears once an operation has run this long, so a one-item
/// trash does not flash it.
pub const APPEAR_AFTER_MS: u64 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Trash,
    Copy,
    Move,
    Rename,
    NewFolder,
    NewFile,
    Compress,
    Extract,
    Open,
    Export,
    Restore,
    EmptyTrash,
    DeleteSelected,
    PermanentDelete,
    Undo,
    Resume,
    CleanUp,
    TakeOwnership,
}

impl OpKind {
    pub fn from_request(request: &Request) -> Self {
        match request {
            Request::Trash { .. } => OpKind::Trash,
            Request::Copy { .. } => OpKind::Copy,
            Request::Move { .. } => OpKind::Move,
            Request::Rename { .. } => OpKind::Rename,
            Request::NewFolder { .. } => OpKind::NewFolder,
            Request::NewFile { .. } => OpKind::NewFile,
            Request::Compress { .. } => OpKind::Compress,
            Request::Extract { .. } => OpKind::Extract,
            Request::OpenArchiveEntry { .. } => OpKind::Open,
            Request::ExportArchiveEntries { .. } => OpKind::Export,
            Request::Restore { .. } => OpKind::Restore,
            Request::EmptyTrash => OpKind::EmptyTrash,
            Request::DeleteSelected { .. } => OpKind::DeleteSelected,
            Request::DeletePermanent { .. } => OpKind::PermanentDelete,
            Request::Undo => OpKind::Undo,
            Request::ResumeJob { .. } => OpKind::Resume,
            Request::CleanUpJob { .. } => OpKind::CleanUp,
            Request::TakeOwnership { .. } => OpKind::TakeOwnership,
        }
    }

    pub fn verb(self) -> &'static str {
        match self {
            OpKind::Trash => "Trashing",
            OpKind::Copy => "Copying",
            OpKind::Move => "Moving",
            OpKind::Rename => "Renaming",
            OpKind::NewFolder => "Creating a folder",
            OpKind::NewFile => "Creating a file",
            OpKind::Compress => "Compressing",
            OpKind::Extract => "Extracting",
            OpKind::Open => "Opening",
            OpKind::Export => "Preparing",
            OpKind::Restore => "Restoring",
            OpKind::EmptyTrash => "Deleting",
            OpKind::DeleteSelected => "Deleting permanently",
            OpKind::PermanentDelete => "Deleting permanently",
            OpKind::Undo => "Undoing",
            OpKind::Resume => "Resuming",
            OpKind::CleanUp => "Cleaning up",
            OpKind::TakeOwnership => "Making yours",
        }
    }
}

/// The progress row's text and bar.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressView {
    pub label: String,
    pub fraction: f64,
    /// "42%" beside the bar, or empty while there is no total yet (P2br).
    pub percent: String,
    pub waiting: usize,
}

impl ProgressView {
    pub fn new(kind: OpKind, progress: &Progress, waiting: usize) -> Self {
        Self {
            label: progress_label(kind, progress, waiting),
            fraction: fraction(progress),
            percent: percent(progress),
            waiting,
        }
    }
}

/// The row's text for `progress` (P2bt): "Counting… 12,345 items" while a big
/// folder is still being counted, "Deleting permanently…" while nothing is
/// known yet (instead of "0 of 0"), otherwise [`label`].
pub fn progress_label(kind: OpKind, progress: &Progress, waiting: usize) -> String {
    let mut text = match progress.counted {
        Some(found) => format!("Counting\u{2026} {} items", grouped(found)),
        None if progress.items_total == 0 => format!("{}\u{2026}", kind.verb()),
        None => return label(kind, progress.items_done, progress.items_total, waiting),
    };
    if waiting > 0 {
        text.push_str(&format!(" — {waiting} waiting"));
    }
    text
}

/// 12345 as "12,345".
pub fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// "Copying 3 of 120", plus "— 1 waiting" when another request is queued.
pub fn label(kind: OpKind, done: usize, total: usize, waiting: usize) -> String {
    let mut text = if kind == OpKind::Export {
        format!("Preparing {done} of {total} items for another app")
    } else {
        format!("{} {done} of {total}", kind.verb())
    };
    if waiting > 0 {
        text.push_str(&format!(" — {waiting} waiting"));
    }
    text
}

/// A byte-driven bar when GIO reported a total, an item-driven one otherwise.
pub fn fraction(progress: &Progress) -> f64 {
    let value = match progress.bytes_total {
        Some(total) if total > 0 => progress.bytes_done as f64 / total as f64,
        _ if progress.items_total > 0 => progress.items_done as f64 / progress.items_total as f64,
        _ => 0.0,
    };
    value.clamp(0.0, 1.0)
}

/// The bar's fraction as a whole percent, rounded down so the row never
/// says "100%" before the job is done. Empty while the job has no total yet
/// (no byte total and no item count), rather than a misleading "0%".
pub fn percent(progress: &Progress) -> String {
    if progress.counted.is_some() {
        return String::new();
    }
    let has_total = progress.bytes_total.is_some_and(|total| total > 0) || progress.items_total > 0;
    if !has_total {
        return String::new();
    }
    percent_of(fraction(progress))
}

/// `fraction` (0.0–1.0) as "0%" … "100%", rounded down.
pub fn percent_of(fraction: f64) -> String {
    let whole = (fraction.clamp(0.0, 1.0) * 100.0).floor() as u32;
    format!("{whole}%")
}

/// The row appears only after [`APPEAR_AFTER_MS`] has passed.
pub fn row_visible(elapsed: Duration) -> bool {
    elapsed >= Duration::from_millis(APPEAR_AFTER_MS)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub done: usize,
    pub skipped: usize,
    pub refused: usize,
    pub failed: usize,
    pub cancelled: usize,
}

impl Counts {
    pub fn total(self) -> usize {
        self.done + self.skipped + self.refused + self.failed + self.cancelled
    }

    fn not_done(self) -> usize {
        self.total() - self.done
    }
}

pub fn counts(report: &Report) -> Counts {
    let mut counts = Counts::default();
    for item in &report.items {
        match item.outcome {
            ItemOutcome::Done => counts.done += 1,
            ItemOutcome::Skipped | ItemOutcome::SkippedWith(_) => counts.skipped += 1,
            ItemOutcome::Refused(_) => counts.refused += 1,
            ItemOutcome::Failed(_) => counts.failed += 1,
            ItemOutcome::Cancelled => counts.cancelled += 1,
        }
    }
    counts
}

fn items(count: usize) -> String {
    if count == 1 {
        "1 item".to_string()
    } else {
        format!("{count} items")
    }
}

fn tail(counts: Counts) -> String {
    tail_with_skipped(counts, "skipped")
}

fn tail_with_skipped(counts: Counts, skipped: &str) -> String {
    let mut parts = Vec::new();
    for (count, label) in [
        (counts.failed, "failed"),
        (counts.refused, "refused"),
        (counts.skipped, skipped),
        (counts.cancelled, "cancelled"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(": {}", parts.join(", "))
    }
}

/// The short status-line summary for a completed request.
pub fn summary(request: &Request, report: &Report) -> String {
    if *request == Request::Undo {
        return "Undid the last file operation".to_string();
    }

    let counts = counts(report);
    let total = counts.total();
    if total == 0 {
        return "Nothing to do".to_string();
    }
    // P2bl: a full drive is named, never left as a raw error line. Chosen
    // from the report's typed marker (ENOSPC by its code), not the text.
    if let Some(target) = &report.no_space {
        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| target.display().to_string());
        return format!(
            "The drive is full: “{name}” was only partly written, so it's incomplete ({} of {} items done)",
            counts.done, total
        );
    }

    match request {
        Request::Trash { .. } => {
            if counts.done == 0 && report.cancelled && counts.cancelled == total {
                // Also the no-room question's answer (P2bm): Cancel, or
                // Delete Permanently, which runs as its own job.
                "Nothing was moved to the trash".to_string()
            } else if counts.not_done() == 0 {
                format!("Moved {} to the trash", items(counts.done))
            } else {
                format!(
                    "Moved {} of {} items to the trash{}",
                    counts.done,
                    total,
                    tail(counts)
                )
            }
        }
        Request::Copy { .. } => {
            if counts.not_done() == 0 {
                format!("Copied {}", items(counts.done))
            } else {
                format!("Copied {} of {}{}", counts.done, total, tail(counts))
            }
        }
        Request::Move { .. } => {
            if counts.not_done() == 0 {
                format!("Moved {}", items(counts.done))
            } else {
                format!("Moved {} of {}{}", counts.done, total, tail(counts))
            }
        }
        Request::Rename { .. } => {
            if counts.not_done() == 0 {
                "Renamed 1 item".to_string()
            } else {
                format!("Renamed 0 of 1{}", tail(counts))
            }
        }
        Request::NewFolder { .. } => {
            let name = report
                .items
                .first()
                .and_then(|item| item.target.as_deref())
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "folder".to_string());
            if counts.not_done() == 0 {
                format!("Created folder “{name}”")
            } else {
                format!("Created 0 of 1 folder{}", tail(counts))
            }
        }
        Request::NewFile { .. } => {
            let name = report
                .items
                .first()
                .and_then(|item| item.target.as_deref())
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string());
            if counts.not_done() == 0 {
                format!("Created file “{name}”")
            } else {
                format!("Created 0 of 1 file{}", tail(counts))
            }
        }
        Request::Compress { paths, .. } => {
            let name = report
                .items
                .iter()
                .find(|item| item.action == Action::Compress && item.outcome == ItemOutcome::Done)
                .and_then(|item| item.target.as_deref())
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "the archive".to_string());
            if counts.done > 0 {
                format!(
                    "Compressed {} into {name}{}",
                    items(paths.len()),
                    tail(counts)
                )
            } else if report.cancelled && counts.cancelled == total {
                "Compression cancelled".to_string()
            } else {
                format!("Compressed 0 items into {name}{}", tail(counts))
            }
        }
        Request::Extract {
            archive, to, wrap, ..
        } => {
            let archive_name = archive
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "the archive".to_string());
            if counts.done > 0 {
                match wrap {
                    Some(wrap) => {
                        format!(
                            "Extracted {archive_name} to {}{}",
                            Path::new(wrap).display(),
                            tail(counts)
                        )
                    }
                    None => format!(
                        "Extracted {} to {}{}",
                        items(counts.done),
                        to.display(),
                        tail(counts)
                    ),
                }
            } else if report.cancelled && counts.cancelled == total {
                "Extraction cancelled".to_string()
            } else {
                format!("Extracted 0 items to {}{}", to.display(), tail(counts))
            }
        }
        Request::OpenArchiveEntry { entry, .. } => {
            let name = Path::new(entry)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.to_string_lossy().into_owned());
            if counts.done > 0 {
                format!("Opened a read-only copy of {name}")
            } else if report.cancelled {
                "Opening cancelled".to_string()
            } else {
                format!("Could not open {name}{}", tail(counts))
            }
        }
        Request::ExportArchiveEntries { .. } => {
            if counts.done > 0 {
                format!(
                    "Prepared {} for another app{}",
                    items(counts.done),
                    tail(counts)
                )
            } else if report.cancelled {
                "Preparing for another app was cancelled".to_string()
            } else {
                format!("Prepared 0 items for another app{}", tail(counts))
            }
        }
        Request::Restore { .. } => {
            if counts.not_done() == 0 {
                format!("Restored {}", items(counts.done))
            } else {
                format!("Restored {} of {}{}", counts.done, total, tail(counts))
            }
        }
        Request::EmptyTrash => {
            if counts.done == 0 && report.cancelled && counts.cancelled == total {
                "Emptying Trash cancelled".to_string()
            } else if counts.not_done() == 0 {
                format!("Emptied Trash: {} permanently deleted", items(counts.done))
            } else {
                format!(
                    "Deleted {} of {}{}",
                    counts.done,
                    total,
                    tail_with_skipped(counts, "already gone")
                )
            }
        }
        Request::DeleteSelected { .. } => {
            if counts.done == 0 && report.cancelled && counts.cancelled == total {
                "Permanent deletion cancelled".to_string()
            } else if counts.not_done() == 0 {
                format!("Permanently deleted {}", items(counts.done))
            } else {
                format!(
                    "Permanently deleted {} of {}{}",
                    counts.done,
                    total,
                    tail_with_skipped(counts, "already gone")
                )
            }
        }
        Request::TakeOwnership { .. } => {
            if counts.done == 0 && report.cancelled && counts.cancelled == total {
                "Cancelled: nothing was changed".to_string()
            } else if counts.not_done() == 0 {
                format!("Made {} yours", items(counts.done))
            } else {
                format!(
                    "Made {} of {} items yours{}",
                    counts.done,
                    total,
                    tail(counts)
                )
            }
        }
        Request::DeletePermanent { .. } => {
            if counts.done == 0 && report.cancelled && counts.cancelled == total {
                "Permanent deletion cancelled".to_string()
            } else if counts.not_done() == 0 {
                format!("Permanently deleted {}", items(counts.done))
            } else {
                format!(
                    "Permanently deleted {} of {}{}",
                    counts.done,
                    total,
                    tail(counts)
                )
            }
        }
        Request::Undo => "Undid the last file operation".to_string(),
        Request::ResumeJob { .. } => {
            if counts.not_done() == 0 {
                format!("Finished the interrupted job ({})", items(counts.done))
            } else {
                format!(
                    "Finished {} of {} interrupted items{}",
                    counts.done,
                    total,
                    tail(counts)
                )
            }
        }
        Request::CleanUpJob { .. } => "Cleaned up after the interrupted job".to_string(),
    }
}

fn name_of(item: &fm_core::fileops::ItemResult) -> String {
    if let Some(trash) = &item.trash {
        return trash.uri().as_str().to_string();
    }
    item.source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| item.source.display().to_string())
}

fn subject_of(item: &fm_core::fileops::ItemResult) -> String {
    if let Some(trash) = &item.trash {
        // A name, not the internal trash URI, in user-facing details.
        return trash.uri().name().to_string_lossy().into_owned();
    }
    item.source.display().to_string()
}

/// One line per item that did not succeed, for the details dialog.
pub fn failure_lines(report: &Report) -> Vec<String> {
    report
        .items
        .iter()
        .filter_map(|item| match &item.outcome {
            ItemOutcome::Failed(reason)
            | ItemOutcome::Refused(reason)
            | ItemOutcome::SkippedWith(reason) => Some(format!("{}: {reason}", subject_of(item))),
            // An Empty Trash item that disappeared before the checked delete
            // is skipped, not a failure; tell the user why it remains absent.
            ItemOutcome::Skipped
                if matches!(item.action, Action::Empty | Action::DeleteSelected) =>
            {
                Some(format!("{}: already gone from the Trash", subject_of(item)))
            }
            _ => None,
        })
        .collect()
}

/// The undo record in words: what would be put back or taken away.
pub fn undo_summary(plan: &Plan) -> Option<String> {
    if plan.steps().is_empty() {
        return None;
    }

    let mut restore = 0;
    let mut trash = 0;
    let mut moves = 0;
    let mut renames = 0;
    for step in plan.steps() {
        match step.action {
            Action::Restore => restore += 1,
            Action::Trash => trash += 1,
            Action::Move => moves += 1,
            Action::Rename => renames += 1,
            Action::Copy
            | Action::NewFolder
            | Action::NewFile
            | Action::Compress
            | Action::Extract
            | Action::Open
            | Action::Export
            | Action::Empty
            | Action::DeleteSelected
            | Action::PermanentDelete
            | Action::TakeOwnership => {}
        }
    }

    let mut parts = Vec::new();
    if restore > 0 {
        parts.push(format!("restored {}", items(restore)));
    }
    if trash > 0 {
        parts.push(format!("trashed {}", items(trash)));
    }
    if moves > 0 {
        parts.push(format!("moved {} back", items(moves)));
    }
    if renames > 0 {
        parts.push("renamed 1 item back".to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

/// "Undid: restored 1 item; 2 not undone: a.txt (the target exists), ..."
pub fn undo_status(plan: &Plan, report: &Report) -> String {
    let base = format!(
        "Undid: {}",
        undo_summary(plan).unwrap_or_else(|| "nothing".to_string())
    );
    let problems: Vec<String> = report
        .items
        .iter()
        .filter_map(|item| match &item.outcome {
            ItemOutcome::Failed(reason) | ItemOutcome::Refused(reason) => {
                Some(format!("{} ({reason})", name_of(item)))
            }
            ItemOutcome::Cancelled => Some(format!("{} (cancelled)", name_of(item))),
            _ => None,
        })
        .collect();
    if problems.is_empty() {
        base
    } else {
        format!(
            "{base}; {} not undone: {}",
            problems.len(),
            problems.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::fileops::{ItemResult, Progress};

    fn report(outcomes: &[ItemOutcome]) -> Report {
        Report {
            cancelled: outcomes.contains(&ItemOutcome::Cancelled),
            password_need: None,
            no_space: None,
            items: outcomes
                .iter()
                .enumerate()
                .map(|(index, outcome)| ItemResult {
                    action: Action::Copy,
                    source: std::path::PathBuf::from(format!("/tmp/file{index}.txt")),
                    target: Some(std::path::PathBuf::from(format!(
                        "/tmp/dst/file{index}.txt"
                    ))),
                    trash: None,
                    outcome: outcome.clone(),
                })
                .collect(),
        }
    }

    #[test]
    fn counting_and_getting_ready_replace_zero_of_zero() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000), "1,000");
        assert_eq!(grouped(102_345), "102,345");
        assert_eq!(grouped(1_234_567), "1,234,567");
        let ready = Progress::default();
        assert_eq!(
            progress_label(OpKind::PermanentDelete, &ready, 0),
            "Deleting permanently\u{2026}"
        );
        let counting = Progress {
            items_total: 1,
            counted: Some(12_345),
            ..Progress::default()
        };
        let view = ProgressView::new(OpKind::PermanentDelete, &counting, 1);
        assert_eq!(view.label, "Counting\u{2026} 12,345 items — 1 waiting");
        assert_eq!(view.percent, "");
        let deleting = Progress {
            items_total: 1,
            bytes_done: 50,
            bytes_total: Some(200),
            ..Progress::default()
        };
        let view = ProgressView::new(OpKind::PermanentDelete, &deleting, 0);
        assert_eq!(view.label, "Deleting permanently 0 of 1");
        assert_eq!(view.percent, "25%");
    }

    #[test]
    fn the_percent_rounds_down_and_waits_for_a_total() {
        assert_eq!(percent_of(0.0), "0%");
        assert_eq!(percent_of(0.5), "50%");
        assert_eq!(percent_of(0.999), "99%");
        assert_eq!(percent_of(1.0), "100%");
        assert_eq!(percent_of(1.5), "100%");
        assert_eq!(percent_of(-0.2), "0%");

        let counting = Progress {
            items_done: 0,
            items_total: 0,
            bytes_done: 0,
            bytes_total: None,
            counted: None,
        };
        assert_eq!(percent(&counting), "");
        let zero_bytes = Progress {
            bytes_total: Some(0),
            ..counting
        };
        assert_eq!(percent(&zero_bytes), "");
        let items = Progress {
            items_done: 1,
            items_total: 3,
            ..counting
        };
        assert_eq!(percent(&items), "33%");
        let bytes = Progress {
            items_done: 0,
            items_total: 1,
            bytes_done: 999,
            bytes_total: Some(1000),
            counted: None,
        };
        assert_eq!(percent(&bytes), "99%");
        let view = ProgressView::new(OpKind::Trash, &bytes, 0);
        assert_eq!(view.percent, "99%");
        assert_eq!(view.label, "Trashing 0 of 1");
    }

    #[test]
    fn the_row_waits_half_a_second_and_then_shows_the_operation() {
        assert!(!row_visible(Duration::from_millis(0)));
        assert!(!row_visible(Duration::from_millis(499)));
        assert!(row_visible(Duration::from_millis(500)));
        assert!(row_visible(Duration::from_secs(5)));

        let progress = Progress {
            items_done: 3,
            items_total: 120,
            bytes_done: 0,
            bytes_total: None,
            counted: None,
        };
        assert_eq!(
            ProgressView::new(OpKind::Copy, &progress, 0).label,
            "Copying 3 of 120"
        );
        assert_eq!(
            ProgressView::new(OpKind::Copy, &progress, 1).label,
            "Copying 3 of 120 — 1 waiting"
        );
        assert_eq!(
            ProgressView::new(OpKind::Trash, &progress, 2).label,
            "Trashing 3 of 120 — 2 waiting"
        );
    }

    #[test]
    fn the_bar_prefers_bytes_and_falls_back_to_items() {
        let bytes = Progress {
            items_done: 1,
            items_total: 4,
            bytes_done: 25,
            bytes_total: Some(100),
            counted: None,
        };
        assert_eq!(fraction(&bytes), 0.25);
        let items = Progress {
            items_done: 1,
            items_total: 4,
            bytes_done: 99,
            bytes_total: None,
            counted: None,
        };
        assert_eq!(fraction(&items), 0.25);
        let zero = Progress {
            items_done: 0,
            items_total: 0,
            bytes_done: 0,
            bytes_total: None,
            counted: None,
        };
        assert_eq!(fraction(&zero), 0.0);
        let over = Progress {
            items_done: 9,
            items_total: 4,
            bytes_done: 0,
            bytes_total: None,
            counted: None,
        };
        assert_eq!(fraction(&over), 1.0);
    }

    #[test]
    fn summaries_cover_every_outcome_mix() {
        let trash = Request::Trash {
            paths: Vec::new(),
            scope: fm_core::admin::Scope::User,
        };
        assert_eq!(
            summary(
                &trash,
                &report(&[ItemOutcome::Done, ItemOutcome::Done, ItemOutcome::Done])
            ),
            "Moved 3 items to the trash"
        );
        assert_eq!(
            summary(&trash, &report(&[ItemOutcome::Done])),
            "Moved 1 item to the trash"
        );

        let copy = Request::Copy {
            scope: fm_core::admin::Scope::User,
            target_scope: fm_core::admin::Scope::User,
            paths: Vec::new(),
            to: std::path::PathBuf::from("/tmp/dst"),
            helper: false,
        };
        let outcomes = [
            ItemOutcome::Done,
            ItemOutcome::Done,
            ItemOutcome::Failed("no space".into()),
            ItemOutcome::Skipped,
        ];
        assert_eq!(
            summary(&copy, &report(&outcomes)),
            "Copied 2 of 4: 1 failed, 1 skipped"
        );

        let mixed = [
            ItemOutcome::Done,
            ItemOutcome::Refused("the target exists".into()),
            ItemOutcome::Cancelled,
        ];
        assert_eq!(
            summary(&copy, &report(&mixed)),
            "Copied 1 of 3: 1 refused, 1 cancelled"
        );
        assert_eq!(
            summary(&copy, &report(&[ItemOutcome::Done, ItemOutcome::Done])),
            "Copied 2 items"
        );

        let restore = Request::Restore { items: Vec::new() };
        assert_eq!(
            summary(
                &restore,
                &report(&[ItemOutcome::Done, ItemOutcome::Done, ItemOutcome::Done])
            ),
            "Restored 3 items"
        );
        assert_eq!(
            summary(
                &restore,
                &report(&[
                    ItemOutcome::Done,
                    ItemOutcome::Done,
                    ItemOutcome::Failed("the original path is taken".into())
                ])
            ),
            "Restored 2 of 3: 1 failed"
        );

        let empty = Request::EmptyTrash;
        assert_eq!(
            summary(
                &empty,
                &report(&[ItemOutcome::Done, ItemOutcome::Done, ItemOutcome::Done])
            ),
            "Emptied Trash: 3 items permanently deleted"
        );
        assert_eq!(
            summary(
                &empty,
                &report(&[
                    ItemOutcome::Done,
                    ItemOutcome::Done,
                    ItemOutcome::Failed("no permission".into())
                ])
            ),
            "Deleted 2 of 3: 1 failed"
        );

        let selected = Request::DeleteSelected { items: Vec::new() };
        assert_eq!(
            summary(
                &selected,
                &report(&[ItemOutcome::Done, ItemOutcome::Done, ItemOutcome::Done])
            ),
            "Permanently deleted 3 items"
        );
        assert_eq!(
            summary(&selected, &report(&[ItemOutcome::Done])),
            "Permanently deleted 1 item"
        );
        assert_eq!(
            summary(
                &selected,
                &report(&[
                    ItemOutcome::Done,
                    ItemOutcome::Refused("the item changed in the trash".into()),
                    ItemOutcome::Skipped,
                    ItemOutcome::Cancelled,
                ])
            ),
            "Permanently deleted 1 of 4: 1 refused, 1 already gone, 1 cancelled"
        );
        assert!(
            !summary(
                &selected,
                &report(&[ItemOutcome::Done, ItemOutcome::Skipped])
            )
            .contains("Emptied Trash")
        );

        let rename = Request::Rename {
            scope: fm_core::admin::Scope::User,
            path: std::path::PathBuf::from("/tmp/a"),
            name: "b".into(),
        };
        assert_eq!(
            summary(&rename, &report(&[ItemOutcome::Done])),
            "Renamed 1 item"
        );
        assert_eq!(
            summary(
                &rename,
                &report(&[ItemOutcome::Failed("the name is taken".into())])
            ),
            "Renamed 0 of 1: 1 failed"
        );

        let folder = Request::NewFolder {
            scope: fm_core::admin::Scope::User,
            name: "new".into(),
            in_folder: std::path::PathBuf::from("/tmp"),
        };
        let made = Report {
            cancelled: false,
            password_need: None,
            no_space: None,
            items: vec![ItemResult {
                action: Action::NewFolder,
                source: std::path::PathBuf::from("/tmp"),
                target: Some(std::path::PathBuf::from("/tmp/new")),
                trash: None,
                outcome: ItemOutcome::Done,
            }],
        };
        assert_eq!(summary(&folder, &made), "Created folder “new”");

        let file = Request::NewFile {
            scope: fm_core::admin::Scope::User,
            name: "empty.txt".into(),
            in_folder: std::path::PathBuf::from("/tmp"),
        };
        let made = Report {
            cancelled: false,
            password_need: None,
            no_space: None,
            items: vec![ItemResult {
                action: Action::NewFile,
                source: std::path::PathBuf::from("/tmp"),
                target: Some(std::path::PathBuf::from("/tmp/empty.txt")),
                trash: None,
                outcome: ItemOutcome::Done,
            }],
        };
        assert_eq!(summary(&file, &made), "Created file “empty.txt”");
        assert_eq!(OpKind::from_request(&file), OpKind::NewFile);
        assert_eq!(OpKind::NewFile.verb(), "Creating a file");
    }

    #[test]
    fn a_compress_summary_names_the_archive_and_counts_skipped_sources() {
        let request = Request::Compress {
            paths: (0..12)
                .map(|index| std::path::PathBuf::from(format!("/tmp/item{index}.txt")))
                .collect(),
            name: "photos.zip".to_string(),
            kind: fm_core::archive::ArchiveKind::Zip,
            scope: fm_core::admin::Scope::User,
        };
        let report = Report {
            cancelled: false,
            password_need: None,
            no_space: None,
            items: vec![
                ItemResult {
                    action: Action::Compress,
                    source: std::path::PathBuf::from("/tmp"),
                    target: Some(std::path::PathBuf::from("/tmp/photos.zip")),
                    trash: None,
                    outcome: ItemOutcome::Done,
                },
                ItemResult {
                    action: Action::Compress,
                    source: std::path::PathBuf::from("/tmp/link"),
                    target: None,
                    trash: None,
                    outcome: ItemOutcome::SkippedWith(
                        "7z archives cannot store symbolic links".to_string(),
                    ),
                },
            ],
        };
        assert_eq!(
            summary(&request, &report),
            "Compressed 12 items into photos.zip: 1 skipped"
        );
        assert_eq!(
            failure_lines(&report),
            ["/tmp/link: 7z archives cannot store symbolic links"]
        );
        assert_eq!(OpKind::from_request(&request), OpKind::Compress);
        assert_eq!(OpKind::Compress.verb(), "Compressing");
    }

    #[test]
    fn failures_list_the_path_and_the_message() {
        let report = report(&[
            ItemOutcome::Done,
            ItemOutcome::Failed("no space".into()),
            ItemOutcome::Refused("the target exists".into()),
            ItemOutcome::Skipped,
        ]);
        let lines = failure_lines(&report);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("file1.txt: no space"));
        assert!(lines[1].contains("file2.txt: the target exists"));
    }

    #[test]
    fn an_empty_mixed_result_reports_each_kind_and_visible_details() {
        let uri = fm_core::fileops::TrashUri::parse("trash:///a.txt").unwrap();
        let identity = fm_core::fileops::TrashIdentity::new(uri, None, None, None);
        let empty_report = Report {
            cancelled: true,
            password_need: None,
            no_space: None,
            items: vec![
                ItemResult {
                    action: Action::Empty,
                    source: std::path::PathBuf::new(),
                    target: None,
                    trash: Some(identity.clone()),
                    outcome: ItemOutcome::Done,
                },
                ItemResult {
                    action: Action::Empty,
                    source: std::path::PathBuf::new(),
                    target: None,
                    trash: Some(identity.clone()),
                    outcome: ItemOutcome::Skipped,
                },
                ItemResult {
                    action: Action::Empty,
                    source: std::path::PathBuf::new(),
                    target: None,
                    trash: Some(identity.clone()),
                    outcome: ItemOutcome::Refused(
                        "Cannot verify this Trash item is unchanged".into(),
                    ),
                },
                ItemResult {
                    action: Action::Empty,
                    source: std::path::PathBuf::new(),
                    target: None,
                    trash: Some(identity),
                    outcome: ItemOutcome::Cancelled,
                },
            ],
        };
        let summary = summary(&Request::EmptyTrash, &empty_report);
        assert_eq!(
            summary,
            "Deleted 1 of 4: 1 refused, 1 already gone, 1 cancelled"
        );
        assert!(!summary.contains("Emptied Trash"));
        let details = failure_lines(&empty_report);
        assert_eq!(details.len(), 2);
        assert_eq!(details[0], "a.txt: already gone from the Trash");
        assert_eq!(
            details[1],
            "a.txt: Cannot verify this Trash item is unchanged"
        );
        assert!(details.iter().all(|line| !line.contains("trash:///")));
    }
}
