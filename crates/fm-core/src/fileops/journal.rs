// SPDX-License-Identifier: GPL-3.0-or-later
//! The record of a running copy, move or delete (P2bn; Kyle, Dec 9, 2026).
//!
//! One TOML file per job in `$XDG_STATE_HOME/gimbal-files/jobs/`, written
//! atomically (`fsutil::save_atomic`: temp file, fsync, rename) before a job
//! first writes a copy and then for each group of items (`batch`), and removed
//! when the job ends by itself or is cancelled. A file left there means the process stopped
//! mid-job (it was killed, crashed, or the computer shut off): the next
//! launch offers to resume it or clean up after it.
//!
//! Paths are stored percent-encoded byte by byte, as `.trashinfo` does, so a
//! non-UTF-8 name survives. A file that doesn't parse is set aside as
//! `<name>.bad`, never acted on.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use super::home_trash::Reserved;
use super::trashinfo;

/// The journal format's version.
const VERSION: i64 = 1;

/// Set while the running job is stopped by Stop and Close.
static CLOSING: AtomicBool = AtomicBool::new(false);

/// The running job is about to be cancelled only because the app is closing,
/// so it keeps its journal: the next launch offers to resume it, as Stop and
/// Close says.
pub fn keep_stopped_jobs() {
    CLOSING.store(true, Ordering::SeqCst);
}

/// Another job begins, so the app stayed open after all (the person called the
/// quit off at a later question). A cancel is an ordinary one again.
pub fn end_stopped_jobs() {
    CLOSING.store(false, Ordering::SeqCst);
}

pub(super) fn keeps_stopped_jobs() -> bool {
    CLOSING.load(Ordering::SeqCst)
}

/// The folder the journals live in.
pub fn default_dir() -> Option<PathBuf> {
    crate::logfile::default_state_dir().map(|state| state.join("jobs"))
}

/// What a job does with its items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Copy,
    Move,
    /// Into the Trash on the main drive (P2bm).
    Trash,
}

impl JobKind {
    fn as_str(self) -> &'static str {
        match self {
            JobKind::Copy => "copy",
            JobKind::Move => "move",
            JobKind::Trash => "trash",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "copy" => Some(JobKind::Copy),
            "move" => Some(JobKind::Move),
            "trash" => Some(JobKind::Trash),
            _ => None,
        }
    }

    /// The verb in "A copy to … was interrupted".
    pub fn noun(self) -> &'static str {
        match self {
            JobKind::Copy => "copy",
            JobKind::Move => "move",
            JobKind::Trash => "move to the Trash",
        }
    }
}

/// Where one top-level item had got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    /// Not started.
    Pending,
    /// Being copied (a move between drives, a copy, a delete from another
    /// drive). The original is untouched.
    Copying,
    /// The copy is complete and on disk; the originals are about to be
    /// removed (a move or delete between drives).
    Copied,
    /// The originals are being removed after the checked copy.
    Removing,
    Done,
    Failed,
    Skipped,
}

impl ItemState {
    fn as_str(self) -> &'static str {
        match self {
            ItemState::Pending => "pending",
            ItemState::Copying => "copying",
            ItemState::Copied => "copied",
            ItemState::Removing => "removing",
            ItemState::Done => "done",
            ItemState::Failed => "failed",
            ItemState::Skipped => "skipped",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "pending" => ItemState::Pending,
            "copying" => ItemState::Copying,
            "copied" => ItemState::Copied,
            "removing" => ItemState::Removing,
            "done" => ItemState::Done,
            "failed" => ItemState::Failed,
            "skipped" => ItemState::Skipped,
            _ => return None,
        })
    }

    /// Whether a resume has something left to do for the item.
    pub fn unfinished(self) -> bool {
        matches!(
            self,
            ItemState::Pending | ItemState::Copying | ItemState::Copied | ItemState::Removing
        )
    }
}

/// What the person answered about an item whose target already existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    KeepBoth,
    Replace,
}

impl Answer {
    fn as_str(self) -> &'static str {
        match self {
            Answer::KeepBoth => "keep-both",
            Answer::Replace => "replace",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "keep-both" => Some(Answer::KeepBoth),
            "replace" => Some(Answer::Replace),
            _ => None,
        }
    }
}

/// One top-level item of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobItem {
    pub source: PathBuf,
    /// Its final place: the copy's or move's target, or its entry in
    /// `Trash/files` (known once the trash name is reserved).
    pub target: Option<PathBuf>,
    pub state: ItemState,
    /// The answer to carry out while the item is `Pending`. Without one (or in
    /// a journal from before Gimbal Files recorded it) a resume leaves an
    /// existing target alone.
    pub answer: Option<Answer>,
    /// The source's size and modification time when the job was planned, for
    /// reading a journal by eye. What a resume trusts is the note beside the
    /// journal (`PartialNote`), which knows files inside folders too.
    pub size: u64,
    pub mtime: i64,
    /// A delete from another drive: its reserved `.trashinfo`.
    pub trash_info: Option<PathBuf>,
    /// A delete from another drive: where the copy is written before it's
    /// moved into `Trash/files` (`Trash/.gimbal-part/<name>`).
    pub staging: Option<PathBuf>,
}

impl JobItem {
    pub fn new(source: PathBuf, target: Option<PathBuf>) -> Self {
        let (size, mtime) = facts(&source);
        Self {
            source,
            target,
            state: ItemState::Pending,
            answer: None,
            size,
            mtime,
            trash_info: None,
            staging: None,
        }
    }
}

fn facts(path: &Path) -> (u64, i64) {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path)
        .map(|metadata| (metadata.len(), metadata.mtime()))
        .unwrap_or((0, 0))
}

/// Which version of a file was read: its size, and when its contents and its
/// record last changed, to the nanosecond.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceStamp {
    pub size: u64,
    /// Nanoseconds since 1970.
    pub mtime: i64,
    pub ctime: i64,
}

impl SourceStamp {
    pub fn of(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let nanos = |seconds: i64, rest: i64| seconds.saturating_mul(1_000_000_000) + rest;
        Self {
            size: metadata.len(),
            mtime: nanos(metadata.mtime(), metadata.mtime_nsec()),
            ctime: nanos(metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// The big file a job is copying right now, and which version of it. It sits
/// beside the journal as `<job>.partial`, written before the file's hidden
/// partial copy is begun. A resume continues that partial only when the note
/// names the same file, unchanged since; anything else starts the file over.
/// Without it, an original edited after the job stopped was joined onto the
/// old version's first part, and then removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialNote {
    pub source: PathBuf,
    pub stamp: SourceStamp,
}

impl PartialNote {
    /// Where the note of the job with this journal is kept.
    pub fn path_for(journal: &Path) -> PathBuf {
        journal.with_extension("partial")
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut document = DocumentMut::new();
        document["version"] = value(VERSION);
        document["source"] = value(trashinfo::percent_encode(&self.source));
        document["size"] = value(i64::try_from(self.stamp.size).unwrap_or(i64::MAX));
        document["mtime"] = value(self.stamp.mtime);
        document["ctime"] = value(self.stamp.ctime);
        crate::fsutil::save_atomic(path, &document.to_string())
    }

    /// The note at `path`; `None` when there is none or it doesn't parse.
    pub fn load(path: &Path) -> Option<Self> {
        let document: DocumentMut = fs::read_to_string(path).ok()?.parse().ok()?;
        let int = |key: &str| document.get(key).and_then(Item::as_integer);
        if int("version") != Some(VERSION) {
            return None;
        }
        Some(Self {
            source: document
                .get("source")
                .and_then(Item::as_str)
                .and_then(trashinfo::percent_decode_path)?,
            stamp: SourceStamp {
                size: u64::try_from(int("size")?).ok()?,
                mtime: int("mtime")?,
                ctime: int("ctime")?,
            },
        })
    }
}

/// This process's mark in its journals' ids: its PID and start time, since
/// a PID alone repeats after a restart and would hide an interrupted job
/// from the next launch.
fn process_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        format!("p{}t{nanos:x}", std::process::id())
    })
}

/// Everything the journal holds about one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub id: String,
    pub kind: JobKind,
    /// The folder a copy or move goes to.
    pub destination: Option<PathBuf>,
    /// Unix seconds.
    pub started: i64,
    pub items: Vec<JobItem>,
}

impl JobRecord {
    pub fn new(kind: JobKind, destination: Option<PathBuf>, items: Vec<JobItem>) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        let id = format!(
            "{started}-{}-{}",
            process_token(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        Self {
            id,
            kind,
            destination,
            started,
            items,
        }
    }

    /// Items finished (done or skipped), and all items.
    pub fn progress(&self) -> (usize, usize) {
        let finished = self
            .items
            .iter()
            .filter(|item| matches!(item.state, ItemState::Done | ItemState::Skipped))
            .count();
        (finished, self.items.len())
    }

    pub fn to_toml(&self) -> String {
        let mut document = DocumentMut::new();
        document["version"] = value(VERSION);
        document["id"] = value(self.id.as_str());
        document["kind"] = value(self.kind.as_str());
        document["started"] = value(self.started);
        if let Some(destination) = &self.destination {
            document["destination"] = value(trashinfo::percent_encode(destination));
        }
        let mut items = ArrayOfTables::new();
        for item in &self.items {
            let mut table = Table::new();
            table["source"] = value(trashinfo::percent_encode(&item.source));
            if let Some(target) = &item.target {
                table["target"] = value(trashinfo::percent_encode(target));
            }
            table["state"] = value(item.state.as_str());
            if let Some(answer) = item.answer {
                table["answer"] = value(answer.as_str());
            }
            table["size"] = value(i64::try_from(item.size).unwrap_or(i64::MAX));
            table["mtime"] = value(item.mtime);
            if let Some(info) = &item.trash_info {
                table["trash_info"] = value(trashinfo::percent_encode(info));
            }
            if let Some(staging) = &item.staging {
                table["staging"] = value(trashinfo::percent_encode(staging));
            }
            items.push(table);
        }
        document["items"] = Item::ArrayOfTables(items);
        document.to_string()
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let document: DocumentMut = text.parse().map_err(|error| format!("{error}"))?;
        let int = |item: &Item| item.as_integer();
        let path = |item: &Item| item.as_str().and_then(trashinfo::percent_decode_path);
        if document.get("version").and_then(int) != Some(VERSION) {
            return Err("an unknown journal version".to_string());
        }
        let kind = document
            .get("kind")
            .and_then(Item::as_str)
            .and_then(JobKind::parse)
            .ok_or("no kind")?;
        let mut items = Vec::new();
        for table in document
            .get("items")
            .and_then(Item::as_array_of_tables)
            .ok_or("no items")?
            .iter()
        {
            let get = |key: &str| table.get(key);
            items.push(JobItem {
                source: get("source")
                    .and_then(path)
                    .ok_or("an item has no source")?,
                target: get("target").and_then(path),
                state: get("state")
                    .and_then(Item::as_str)
                    .and_then(ItemState::parse)
                    .ok_or("an item has no state")?,
                answer: get("answer").and_then(Item::as_str).and_then(Answer::parse),
                size: get("size")
                    .and_then(int)
                    .and_then(|size| u64::try_from(size).ok())
                    .unwrap_or(0),
                mtime: get("mtime").and_then(int).unwrap_or(0),
                trash_info: get("trash_info").and_then(path),
                staging: get("staging").and_then(path),
            });
        }
        Ok(Self {
            id: document
                .get("id")
                .and_then(Item::as_str)
                .ok_or("no id")?
                .to_string(),
            kind,
            destination: document.get("destination").and_then(path),
            started: document.get("started").and_then(int).unwrap_or(0),
            items,
        })
    }
}

/// A job's journal on disk while it runs.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    pub record: JobRecord,
}

impl Journal {
    /// A journal for a job about to start. It isn't on disk until its first
    /// write: a job that only renames never needs one.
    pub fn new(dir: &Path, record: JobRecord) -> Self {
        Self {
            path: dir.join(format!("{}.toml", record.id)),
            record,
        }
    }

    /// Continue an interrupted job's journal.
    pub fn reopen(job: InterruptedJob) -> Self {
        Self {
            path: job.path,
            record: job.record,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn save(&self) -> std::io::Result<()> {
        crate::fsutil::save_atomic(&self.path, &self.record.to_toml())
    }

    /// Remember an item's new state, for the next write.
    pub fn mark(&mut self, index: usize, state: ItemState) {
        if let Some(item) = self.record.items.get_mut(index) {
            item.state = state;
        }
    }

    /// Remember a delete's reserved trash names, for the next write.
    pub(super) fn mark_reserved(&mut self, index: usize, reserved: &Reserved) {
        if let Some(item) = self.record.items.get_mut(index) {
            item.target = Some(reserved.entry.clone());
            item.trash_info = Some(reserved.info.clone());
            item.staging = Some(reserved.staging.clone());
            item.state = ItemState::Copying;
        }
    }

    /// Write the journal. One that can't be written is logged; the job
    /// carries on (it's a record, not a lock).
    pub(super) fn save_or_log(&self) {
        if let Err(error) = self.save() {
            super::log_event(&format!(
                "journal: {} couldn't be written: {error}",
                self.path.display()
            ));
        }
    }

    /// Where this job's note about its partial file is kept.
    pub fn partial_note(&self) -> PathBuf {
        PartialNote::path_for(&self.path)
    }

    /// The job was stopped because the app is closing: leave the journal for
    /// the next launch. `false` when that isn't so, or nothing is left to do.
    pub(super) fn leave_for_next_time(&mut self) -> bool {
        let left = self.record.items.iter().any(|item| item.state.unfinished());
        if !left || !keeps_stopped_jobs() {
            return false;
        }
        for item in &mut self.record.items {
            // Its name in the Trash was given back, so it starts over.
            if self.record.kind == JobKind::Trash
                && item.state == ItemState::Copying
                && item.target.as_ref().is_none_or(|entry| !entry.exists())
                && item.trash_info.as_ref().is_none_or(|info| !info.exists())
            {
                *item = JobItem::new(item.source.clone(), None);
            }
        }
        self.save_or_log();
        true
    }

    /// The job ended by itself or was cancelled: nothing to resume.
    pub fn finish(self) {
        remove(&self.path);
    }
}

/// Remove a job's journal and the note beside it.
pub fn remove(journal: &Path) {
    let _ = fs::remove_file(journal);
    let _ = fs::remove_file(PartialNote::path_for(journal));
}

/// Remove what is left of journal writes a killed process never finished
/// (`.<name>.tmp-<pid>-…`, from `fsutil::save_atomic`).
pub(super) fn clear_unfinished_writes(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.rsplit_once(".tmp-"))
            .and_then(|(_, rest)| rest.split('-').next()?.parse::<u32>().ok());
        if pid.is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// A job whose journal was left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedJob {
    pub path: PathBuf,
    pub record: JobRecord,
}

/// The jobs a stopped process left in `dir`, oldest first. A journal that
/// doesn't parse is renamed `<name>.bad` and logged. Journals written by this
/// process (a job still running) are left out.
pub fn interrupted_jobs(dir: &Path) -> Vec<InterruptedJob> {
    let mine = format!("-{}-", process_token());
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        match JobRecord::parse(&text) {
            Ok(record) if record.id.contains(&mine) => {}
            Ok(record) => jobs.push(InterruptedJob { path, record }),
            Err(why) => {
                let bad = path.with_extension("toml.bad");
                let _ = fs::rename(&path, &bad);
                super::log_event(&format!(
                    "journal: {} doesn't parse ({why}); set aside as {}",
                    path.display(),
                    bad.display()
                ));
            }
        }
    }
    jobs.sort_by_key(|job| job.record.started);
    jobs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn a_record_reads_back_with_odd_names() {
        let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/mnt/a b/50%/\xff.bin"));
        let mut item = JobItem::new(odd.clone(), Some(PathBuf::from("/home/k/a b/é")));
        item.state = ItemState::Copied;
        item.answer = Some(Answer::Replace);
        item.size = 7;
        item.mtime = 1_700_000_000;
        item.trash_info = Some(PathBuf::from("/t/info/x.trashinfo"));
        item.staging = Some(PathBuf::from("/t/.gimbal-part/x"));
        let record = JobRecord::new(JobKind::Trash, Some(PathBuf::from("/d")), vec![item]);
        let back = JobRecord::parse(&record.to_toml()).unwrap();
        assert_eq!(back, record);
        assert_eq!(back.items[0].source, odd);
        // A journal from before the answers were recorded still loads.
        let older = record.to_toml().replace("answer = \"replace\"\n", "");
        assert!(!older.contains("answer"));
        assert_eq!(JobRecord::parse(&older).unwrap().items[0].answer, None);
    }

    #[test]
    fn a_partial_note_reads_back_and_goes_with_its_journal() {
        let dir = std::env::temp_dir().join(format!(
            "gimbal-p2bn-note-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let journal = Journal::new(&dir, JobRecord::new(JobKind::Move, None, Vec::new()));
        journal.save().unwrap();
        let note = PartialNote {
            source: PathBuf::from(std::ffi::OsStr::from_bytes(b"/mnt/a b/50%/\xff.bin")),
            stamp: SourceStamp {
                size: 9,
                mtime: 1_700_000_000_123_456_789,
                ctime: 1_700_000_001_987_654_321,
            },
        };
        note.save(&journal.partial_note()).unwrap();
        assert_eq!(PartialNote::load(&journal.partial_note()), Some(note));
        fs::write(dir.join("broken.partial"), "version = 1\nsource = ").unwrap();
        assert_eq!(PartialNote::load(&dir.join("broken.partial")), None);
        journal.finish();
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "only the broken one"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn progress_counts_finished_items() {
        let mut record = JobRecord::new(
            JobKind::Copy,
            None,
            vec![
                JobItem::new("/a".into(), None),
                JobItem::new("/b".into(), None),
                JobItem::new("/c".into(), None),
            ],
        );
        record.items[0].state = ItemState::Done;
        record.items[1].state = ItemState::Skipped;
        assert_eq!(record.progress(), (2, 3));
        assert!(ItemState::Removing.unfinished());
        assert!(!ItemState::Failed.unfinished());
    }

    #[test]
    fn journals_are_listed_and_bad_ones_set_aside() {
        let dir = std::env::temp_dir().join(format!(
            "gimbal-p2bn-journal-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut other = JobRecord::new(JobKind::Copy, None, vec![JobItem::new("/a".into(), None)]);
        // Another process's job (an interrupted one) is listed; this
        // process's own running job isn't.
        other.id = "1-p1t1-0".to_string();
        fs::write(dir.join("old.toml"), other.to_toml()).unwrap();
        let mine = Journal::new(&dir, JobRecord::new(JobKind::Move, None, Vec::new()));
        assert!(
            !mine.path().exists(),
            "nothing is written before it's needed"
        );
        mine.save().unwrap();
        fs::write(dir.join("broken.toml"), "version = 1\nkind = ").unwrap();
        let jobs = interrupted_jobs(&dir);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].record.id, "1-p1t1-0");
        assert!(dir.join("broken.toml.bad").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
