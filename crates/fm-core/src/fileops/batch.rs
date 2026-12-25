// SPDX-License-Identifier: GPL-3.0-or-later
//! Many items at once: one flush and one journal write for a group of them.
//!
//! Files picked one by one each cost two journal writes (about 17 ms) and a
//! `sync --file-system` (about 6 ms), so 500 small files took 12 seconds. Now
//! the job goes on copying while the finished copies wait in a [`Batch`], which
//! is settled every [`BATCH_ITEMS`] items or [`BATCH_TIME`], before an item that
//! will take a while, and before one that replaces a copy in it: one flush for
//! all of them, one journal write, and only then are the originals removed. The
//! rules of P2bn stay:
//!
//! - an item is `Copying` in the journal before anything is written at its
//!   target ([`Track::begin`] writes that ahead for the items that follow);
//! - no original is removed before its copy is on disk and the journal on disk
//!   says `Removing`.
//!
//! A journal may be a little behind: a copy that's whole can still say
//! `Copying`, which a resume finds out by comparing it with its original.
//! Items that are only renamed (a move or a delete on one drive) need neither,
//! and a job of nothing but those writes no journal at all.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::home_trash::{self, Reserved, Route};
use super::journal::{ItemState, JobKind, Journal};
use super::{CopyStop, ItemOutcome, RecordBuilder, Report, Trashed, TreeSize, durable, log_event};
use crate::admin::Scope;

/// The most items that wait for one flush, and that the journal is told about
/// ahead.
const BATCH_ITEMS: usize = 256;
/// How long finished copies wait before the next item is begun. The item being
/// copied is never interrupted for them, so none of [`BIG_ITEM`] or more is
/// begun while any wait.
const BATCH_TIME: Duration = Duration::from_secs(1);
/// An item with this many bytes takes a while: from a tenth of a second on a
/// quick drive to a few seconds on a slow stick.
const BIG_ITEM: u64 = 64 << 20;
/// What a file or folder costs besides its contents, in the time of that many
/// bytes, so a folder of a thousand tiny files takes a while too.
const ENTRY_COST: u64 = 64 << 10;

/// An operations job's journal, or nothing when journals are off. Every call
/// is a no-op without one (P2bn).
pub(super) struct Track(pub(super) Option<Journal>);

impl Track {
    /// Remember an item's state. It reaches the disk with the next write.
    pub(super) fn mark(&mut self, index: usize, state: ItemState) {
        if let Some(journal) = &mut self.0 {
            journal.mark(index, state);
        }
    }

    pub(super) fn save(&mut self) {
        if let Some(journal) = &mut self.0 {
            journal.save_or_log();
        }
    }

    /// Record that the copy to `target` is about to begin. The items after it
    /// that will be copied to a free place are recorded in the same write.
    pub(super) fn begin(&mut self, index: usize, target: &Path) {
        let Some(journal) = &mut self.0 else {
            return;
        };
        let items = &mut journal.record.items;
        let Some(item) = items.get_mut(index) else {
            return;
        };
        if item.state == ItemState::Copying && item.target.as_deref() == Some(target) {
            return;
        }
        item.target = Some(target.to_path_buf());
        item.state = ItemState::Copying;

        // From now on, whatever is at one of these targets is this job's. A
        // place that is taken, or that an earlier item is going to, has a
        // question to it, and its item is recorded in its own turn.
        let mut spoken_for: HashSet<PathBuf> = items[..=index]
            .iter()
            .filter_map(|item| item.target.clone())
            .collect();
        for item in items.iter_mut().skip(index + 1).take(BATCH_ITEMS - 1) {
            let Some(target) = &item.target else {
                continue;
            };
            let free = spoken_for.insert(target.clone()) && fs::symlink_metadata(target).is_err();
            if item.state == ItemState::Pending
                && free
                && (journal.record.kind == JobKind::Copy || !one_drive(&item.source, target))
            {
                item.state = ItemState::Copying;
            }
        }
        journal.save_or_log();
    }

    /// Reserve a name in the Trash for an item from another drive. The items
    /// after it that need one get theirs too, recorded in the same write.
    pub(super) fn reserve(
        &mut self,
        index: usize,
        source: &Path,
        reserved: &mut BTreeMap<usize, Reserved>,
    ) -> Result<Reserved, String> {
        if let Some(mine) = reserved.remove(&index) {
            return Ok(mine);
        }
        let mine = home_trash::reserve_for(source)?;
        let Some(journal) = &mut self.0 else {
            return Ok(mine);
        };
        journal.mark_reserved(index, &mine);
        for later in index + 1..journal.record.items.len().min(index + BATCH_ITEMS) {
            let item = &journal.record.items[later];
            if item.state != ItemState::Pending
                || item.trash_info.is_some()
                || home_trash::route(&item.source, Scope::User) != Route::Home
            {
                continue;
            }
            // One that can't be reserved says why in its own turn.
            if let Ok(theirs) = home_trash::reserve_for(&item.source) {
                journal.mark_reserved(later, &theirs);
                reserved.insert(later, theirs);
            }
        }
        journal.save_or_log();
        Ok(mine)
    }

    /// The job ended in this process.
    pub(super) fn finish(self, cancelled: bool) {
        if let Some(mut journal) = self.0
            && !(cancelled && journal.leave_for_next_time())
        {
            journal.finish();
        }
    }
}

/// Whether moving `source` to `target` is a rename.
fn one_drive(source: &Path, target: &Path) -> bool {
    let source = fs::symlink_metadata(source).ok().map(|m| m.dev());
    source.is_some() && source == target.parent().and_then(home_trash::device_near)
}

/// What is left to do for an item whose copy is made.
pub(super) enum Rest {
    /// Nothing but the flush.
    Copy,
    /// Remove the originals.
    Move,
    /// Put the copy in `Trash/files`, unless it's `placed` there already, and
    /// remove the original. A `fresh` copy was made whole by this run.
    Trash {
        reserved: Reserved,
        placed: bool,
        fresh: bool,
        at: SystemTime,
    },
}

/// One item whose copy is made.
struct Waiting {
    /// Its place in the journal.
    index: usize,
    /// Its line in the report, which says it's done until this fails.
    line: usize,
    source: PathBuf,
    target: PathBuf,
    rest: Rest,
}

/// The items whose copies aren't known to be on disk yet.
#[derive(Default)]
pub(super) struct Batch {
    waiting: Vec<Waiting>,
    since: Option<Instant>,
}

impl Batch {
    /// Add the item the report's last line is about.
    pub(super) fn add(
        &mut self,
        index: usize,
        report: &Report,
        source: &Path,
        target: &Path,
        rest: Rest,
    ) {
        self.waiting.push(Waiting {
            index,
            line: report.items.len().saturating_sub(1),
            source: source.to_path_buf(),
            target: target.to_path_buf(),
            rest,
        });
        self.since.get_or_insert_with(Instant::now);
    }

    /// Settle the batch once it's large or old enough, or when the `next` item
    /// would keep it waiting.
    pub(super) fn settle_if_due(
        &mut self,
        next: TreeSize,
        track: &mut Track,
        report: &mut Report,
        builder: &mut RecordBuilder,
    ) {
        if self.waiting.len() >= BATCH_ITEMS
            || next.bytes + next.entries * ENTRY_COST >= BIG_ITEM
            || self
                .since
                .is_some_and(|since| since.elapsed() >= BATCH_TIME)
        {
            self.settle(track, report, builder);
        }
    }

    /// Settle the batch before a Replace puts what's at `target` in the Trash,
    /// when that is a copy in it: two items of a job can have one name. Until
    /// then the first one's original is still to be compared with its copy.
    pub(super) fn settle_before_replacing(
        &mut self,
        target: &Path,
        track: &mut Track,
        report: &mut Report,
        builder: &mut RecordBuilder,
    ) {
        if self.waiting.iter().any(|item| item.target == target) {
            self.settle(track, report, builder);
        }
    }

    /// Finish every waiting item: flush the copies, write the journal, remove
    /// the originals of a move or a delete, and record what can be undone.
    pub(super) fn settle(
        &mut self,
        track: &mut Track,
        report: &mut Report,
        builder: &mut RecordBuilder,
    ) {
        let mut waiting = std::mem::take(&mut self.waiting);
        self.since = None;
        if waiting.is_empty() {
            return;
        }
        let mut outcomes: Vec<Result<(), CopyStop>> = vec![Ok(()); waiting.len()];

        // P2bn: on disk before anything depends on them.
        let written = waiting.iter().map(|item| match &item.rest {
            Rest::Trash {
                reserved,
                placed: false,
                ..
            } => reserved.staging.clone(),
            _ => item.target.clone(),
        });
        durable::flush_all(&written.collect::<Vec<_>>());
        let mut placed_now = Vec::new();
        for (item, outcome) in waiting.iter_mut().zip(&mut outcomes) {
            if let Rest::Trash {
                reserved, placed, ..
            } = &mut item.rest
                && !*placed
            {
                *outcome = reserved.place(&item.source).map_err(CopyStop::failed);
                *placed = true;
                placed_now.push(item.target.clone());
            }
        }
        durable::flush_all(&placed_now);

        let mut removing = false;
        for (item, outcome) in waiting.iter().zip(&outcomes) {
            if outcome.is_ok() && !matches!(item.rest, Rest::Copy) {
                track.mark(item.index, ItemState::Removing);
                removing = true;
            }
        }
        if removing {
            track.save();
        }

        for (item, outcome) in waiting.into_iter().zip(outcomes) {
            let outcome = outcome.and_then(|()| item.remove_original());
            let state = match &outcome {
                Ok(()) => ItemState::Done,
                Err(_) => ItemState::Failed,
            };
            track.mark(item.index, state);
            match outcome {
                Ok(()) => match item.rest {
                    Rest::Copy => builder.copies.push(item.target),
                    Rest::Move => builder.move_pairs.push((item.source, item.target)),
                    Rest::Trash { at, .. } => {
                        builder
                            .trashed
                            .push(Trashed::at_entry(&item.source, &item.target, at));
                    }
                },
                Err(stop) => {
                    if stop.arrived {
                        builder.arrived.push(item.target);
                    }
                    if let Some(line) = report.items.get_mut(item.line) {
                        line.outcome = ItemOutcome::Failed(stop.why);
                        log_event(&line.line());
                    }
                }
            }
        }
        track.save();
    }
}

impl Waiting {
    fn remove_original(&self) -> Result<(), CopyStop> {
        // Gone already: another item of this job held it, or a stopped job had
        // removed it before the record caught up.
        if fs::symlink_metadata(&self.source).is_err() {
            return Ok(());
        }
        match &self.rest {
            Rest::Copy => Ok(()),
            Rest::Move => super::remove_moved(&self.source, &self.target),
            Rest::Trash {
                reserved, fresh, ..
            } => reserved
                .remove_original(&self.source, *fresh)
                .map_err(CopyStop::failed),
        }
    }
}
