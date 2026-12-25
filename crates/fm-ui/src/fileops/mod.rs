// SPDX-License-Identifier: GPL-3.0-or-later
//! File operations in the window: one worker thread, one queue, progress and
//! the conflict menu.
//!
//! The worker owns `fm-core`'s `FileOperations` and therefore the undo stack.
//! The client never blocks the main thread: it submits a request, polls the
//! worker's events from a main-context timeout, and shows the plan's conflicts
//! one at a time. A second request waits in the client's queue and appears as
//! "1 waiting" in the progress row.

pub mod clipboard;
pub mod conflict;
pub mod dialogs;
mod inhibit;
pub mod keys;
pub mod menu;
pub mod progress;
mod worker;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crate::agent::{GenerationTicket, JobAuthorization};

use fm_core::fileops::{Decisions, Plan, Progress, Report, Request};
use fm_core::workspace::WindowId;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::app::Process;
use crate::fileops::conflict::ConflictFlow;
use crate::fileops::progress::OpKind;

pub use menu::ItemInfo;
pub use progress::ProgressView;
pub use worker::PauseHook as WorkerPause;

/// How often the main context checks the worker's channel.
const POLL_MS: u64 = 30;
/// The file-op client queue is bounded even for ordinary UI work.
pub const MAX_QUEUED_JOBS: usize = 64;

/// The running job, as the close question describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyJob {
    pub id: u64,
    /// "copy", "move", "move to the Trash", …
    pub noun: &'static str,
    /// Bytes done and, when known, the total.
    pub done: u64,
    pub total: Option<u64>,
    /// The folder it writes to, when it has one.
    pub target: Option<PathBuf>,
    /// Jobs waiting behind it.
    pub waiting: usize,
}

/// The copies one export job wrote, and the one folder that holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFiles {
    pub folder: PathBuf,
    pub files: Vec<PathBuf>,
}

/// What the provider's write is waiting for. It runs on the main thread, after
/// the worker has finished or refused the private export request.
pub type ExportDone = Box<dyn FnOnce(Result<ExportFiles, String>)>;

struct Queued {
    id: u64,
    request: Request,
    window: WindowId,
    clear_clipboard: bool,
    dry_run: bool,
    authorization: Option<JobAuthorization>,
}

struct Current {
    id: u64,
    request: Request,
    window: WindowId,
    cancellable: gio::Cancellable,
    started: Instant,
    shown: bool,
    last: Option<Progress>,
    plan: Option<Plan>,
    clear_clipboard: bool,
    /// True while the conflict dialog owns the job; the progress row stays
    /// hidden until the decisions are in.
    answering: bool,
    authorization: Option<JobAuthorization>,
    /// Set by the worker immediately before it calls execute. Revocation may
    /// cancel planning/waiting work, but never pretends to roll back a file
    /// operation that has already begun.
    executing: Arc<AtomicBool>,
}

pub struct FileOps {
    jobs: Sender<worker::WorkerMsg>,
    control: Sender<worker::WorkerMsg>,
    events: Receiver<worker::WorkerEvent>,
    next_id: Cell<u64>,
    queue: RefCell<VecDeque<Queued>>,
    current: RefCell<Option<Current>>,
    poll: RefCell<Option<glib::SourceId>>,
    process: RefCell<Weak<Process>>,
    undo_summary: RefCell<Option<String>>,
    undo_lines: RefCell<Option<Vec<String>>>,
    undo_steps: RefCell<Vec<(std::path::PathBuf, Option<std::path::PathBuf>)>>,
    /// The content provider's waiters, one per private export job.
    export_done: RefCell<HashMap<u64, ExportDone>>,
    baobab: Cell<bool>,
    /// Headless tests drive `poll_once` themselves; adding a GLib source on a
    /// test thread would let another test's main-context iteration touch its
    /// thread-guarded callback.
    manual_poll: bool,
    /// Shutdown waits while a job runs (P2bn).
    inhibitor: RefCell<Option<inhibit::Inhibitor>>,
    /// P2bs: a job to start once another finishes with every item done
    /// (Make Mine and Continue: take ownership, then the delete or move).
    followups: RefCell<HashMap<u64, (WindowId, Request)>>,
}

impl FileOps {
    pub fn new(process: &Rc<Process>) -> Rc<Self> {
        Self::build(process, None, false)
    }

    /// The production worker plus a deterministic test gate at named
    /// boundaries. No second executor or scheduler is introduced.
    #[cfg(test)]
    pub fn with_pause(process: &Rc<Process>, pause: WorkerPause) -> Rc<Self> {
        Self::build(process, Some(pause), true)
    }

    /// A headless test instance whose poll loop is driven by `poll_for_tests`.
    #[cfg(test)]
    pub fn new_manual(process: &Rc<Process>) -> Rc<Self> {
        Self::build(process, None, true)
    }

    fn build(process: &Rc<Process>, pause: Option<WorkerPause>, manual_poll: bool) -> Rc<Self> {
        // The archive-open cache is swept once per process, off the GTK
        // thread. The worker sweeps again after each open. Tests skip the
        // startup sweep so they never touch the user's real cache; the pure
        // sweep has its own scratch-directory test.
        #[cfg(not(test))]
        {
            use std::sync::Once;
            static ONCE: Once = Once::new();
            ONCE.call_once(|| {
                let _ = std::thread::Builder::new()
                    .name("gimbal-archive-cache".to_string())
                    .spawn(|| {
                        let (open, out) =
                            fm_core::fileops::clean_archive_caches(std::time::SystemTime::now());
                        crate::log!(
                            "archive",
                            "removed {open} old archive-open and {out} archive-out cache folder(s)"
                        );
                    });
            });
        }
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let senders = worker::spawn_with_pause(event_tx, pause, process.archive_passwords());
        let baobab = menu::find_on_path("baobab", std::env::var_os("PATH").as_deref()).is_some();
        Rc::new(Self {
            jobs: senders.jobs,
            control: senders.control,
            events: event_rx,
            next_id: Cell::new(0),
            queue: RefCell::new(VecDeque::new()),
            current: RefCell::new(None),
            poll: RefCell::new(None),
            process: RefCell::new(Rc::downgrade(process)),
            undo_summary: RefCell::new(None),
            undo_lines: RefCell::new(None),
            undo_steps: RefCell::new(Vec::new()),
            export_done: RefCell::new(HashMap::new()),
            baobab: Cell::new(baobab),
            manual_poll,
            inhibitor: RefCell::new(None),
            followups: RefCell::new(HashMap::new()),
        })
    }

    /// Queue one request and return its id. The first runs at once; later
    /// ones wait and are shown as "N waiting".
    pub fn submit(
        self: &Rc<Self>,
        window: WindowId,
        request: Request,
        clear_clipboard: bool,
        authorization: Option<JobAuthorization>,
    ) -> u64 {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let job = Queued {
            id,
            request,
            window,
            clear_clipboard,
            dry_run: false,
            authorization,
        };
        let idle = self.current.borrow().is_none();
        if idle {
            self.start(job);
        } else {
            crate::log!(
                "fileops",
                "queued job {id} ({} waiting)",
                self.queue.borrow().len() + 1
            );
            self.queue.borrow_mut().push_back(job);
        }
        self.ensure_poll();
        id
    }

    /// P2bs: queue `request`, then `then` once it finishes with every item
    /// done. A cancelled or partly failed first job drops `then`.
    pub fn submit_then(self: &Rc<Self>, window: WindowId, request: Request, then: Request) -> u64 {
        let id = self.submit(window, request, false, None);
        self.followups.borrow_mut().insert(id, (window, then));
        id
    }

    /// Queue one private export request and call `done` when its report is in.
    /// The provider that asks for the files is the only caller.
    pub fn submit_export(
        self: &Rc<Self>,
        window: WindowId,
        archive: PathBuf,
        entries: Vec<std::ffi::OsString>,
        done: ExportDone,
    ) -> u64 {
        let id = self.submit(
            window,
            Request::ExportArchiveEntries {
                archive,
                entries,
                scope: fm_core::admin::Scope::User,
            },
            false,
            None,
        );
        self.export_done.borrow_mut().insert(id, done);
        id
    }

    /// Queue a read-only dry run on the worker. `trash.empty` planning lists
    /// the trash, so it must not run on the GTK main thread.
    pub fn submit_dry_run(
        self: &Rc<Self>,
        window: WindowId,
        request: Request,
        authorization: Option<JobAuthorization>,
    ) -> u64 {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let job = Queued {
            id,
            request,
            window,
            clear_clipboard: false,
            dry_run: true,
            authorization,
        };
        let idle = self.current.borrow().is_none();
        if idle {
            self.start(job);
        } else {
            self.queue.borrow_mut().push_back(job);
        }
        self.ensure_poll();
        id
    }

    fn start(self: &Rc<Self>, job: Queued) {
        if !job.dry_run && self.inhibitor.borrow().is_none() {
            let why = format!("{} files", OpKind::from_request(&job.request).verb());
            let weak = Rc::downgrade(self);
            let held = inhibit::take(&why, move || {
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(fileops) = weak.upgrade() {
                        crate::log!(
                            "fileops",
                            "shutdown during a job: its record lets the next launch resume it"
                        );
                        fileops.inhibitor.borrow_mut().take();
                    }
                });
            });
            *self.inhibitor.borrow_mut() = held;
        }
        // The job before it has reported, so Stop and Close isn't about this one.
        fm_core::fileops::journal::end_stopped_jobs();
        let cancellable = gio::Cancellable::new();
        let executing = Arc::new(AtomicBool::new(false));
        if self
            .jobs
            .send(worker::WorkerMsg::Start {
                id: job.id,
                request: job.request.clone(),
                cancellable: cancellable.clone(),
                dry_run: job.dry_run,
                authorization: job.authorization.clone(),
                executing: Arc::clone(&executing),
            })
            .is_err()
        {
            crate::log!("fileops", "the worker is gone; job {} dropped", job.id);
            return;
        }
        *self.current.borrow_mut() = Some(Current {
            id: job.id,
            request: job.request.clone(),
            window: job.window,
            cancellable,
            started: Instant::now(),
            shown: false,
            last: None,
            plan: None,
            clear_clipboard: job.clear_clipboard,
            answering: false,
            authorization: job.authorization,
            executing,
        });
        if let Some(process) = self.process.borrow().upgrade() {
            process.fileop_started(job.window, job.id);
        }
        crate::log!(
            "fileops",
            "started job {}: {}",
            job.id,
            job.request.summary()
        );
    }

    fn ensure_poll(self: &Rc<Self>) {
        if self.manual_poll || self.poll.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(Duration::from_millis(POLL_MS), move || {
            let Some(fileops) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            fileops.poll_once()
        });
        *self.poll.borrow_mut() = Some(source);
    }

    #[cfg(test)]
    pub(crate) fn poll_for_tests(self: &Rc<Self>) -> glib::ControlFlow {
        self.poll_once()
    }

    #[cfg(test)]
    pub(crate) fn current_answering(&self) -> bool {
        self.current
            .borrow()
            .as_ref()
            .is_some_and(|current| current.answering)
    }

    fn poll_once(self: &Rc<Self>) -> glib::ControlFlow {
        loop {
            match self.events.try_recv() {
                Ok(event) => self.handle(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        self.maybe_reveal();
        let idle = self.current.borrow().is_none() && self.queue.borrow().is_empty();
        if idle {
            *self.poll.borrow_mut() = None;
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    }

    fn maybe_reveal(self: &Rc<Self>) {
        let reveal = {
            let current = self.current.borrow();
            let Some(current) = current.as_ref() else {
                return;
            };
            if current.shown
                || current.answering
                || !progress::row_visible(current.started.elapsed())
            {
                return;
            }
            (
                current.id,
                current.window,
                current.request.clone(),
                current.plan.as_ref().map_or(0, |plan| plan.steps().len()),
                current.last,
            )
        };
        let (id, window, request, total, last) = reveal;
        let progress = last.unwrap_or(Progress {
            items_total: total,
            ..Progress::default()
        });
        if let Some(current) = self.current.borrow_mut().as_mut()
            && current.id == id
        {
            current.shown = true;
        }
        let view = ProgressView::new(OpKind::from_request(&request), &progress, self.waiting());
        if let Some(process) = self.process.borrow().upgrade() {
            process.fileop_progress(window, id, Some(view));
        }
    }

    fn handle(self: &Rc<Self>, event: worker::WorkerEvent) {
        match event {
            worker::WorkerEvent::Planned { id, plan } => {
                let (window, revoked) = {
                    let mut current = self.current.borrow_mut();
                    let Some(current) = current.as_mut() else {
                        return;
                    };
                    if current.id != id {
                        return;
                    }
                    current.plan = Some(plan.clone());
                    let revoked = current
                        .authorization
                        .as_ref()
                        .is_some_and(|authorization| !authorization.is_active());
                    (current.window, revoked)
                };
                if revoked {
                    // Off can arrive while planning is paused. Never present a
                    // stale conflict/approval prompt for revoked agent work.
                    crate::log!("fileops", "dropping late plan for revoked job {id}");
                    self.cancel_job(id);
                    return;
                }
                let conflicts = plan.decisions().count();
                if plan.request().needs_permanent_confirmation() {
                    if plan.steps().is_empty() {
                        crate::log!(
                            "fileops",
                            "permanent deletion job {id} has nothing to confirm"
                        );
                        self.cancel_current();
                        return;
                    }
                    if let Some(current) = self.current.borrow_mut().as_mut() {
                        current.answering = true;
                    }
                    if let Some(process) = self.process.borrow().upgrade() {
                        crate::log!(
                            "fileops",
                            "permanent-delete confirmation for job {id}: {} item(s)",
                            plan.steps().len()
                        );
                        process.fileop_empty_confirmation(window, id, plan.clone());
                    }
                } else if let Some(room) = plan.trash_room().cloned()
                    && self
                        .current
                        .borrow()
                        .as_ref()
                        .is_some_and(|current| current.authorization.is_none())
                {
                    // P2bm: the Trash on the main drive hasn't room for the
                    // items from other drives. Only the person at the window
                    // may choose Delete Permanently; agent and CLI jobs run
                    // on and get the refusal.
                    crate::log!(
                        "fileops",
                        "no room in the Trash for job {id}: needs {}, {} free",
                        room.needed,
                        room.free
                    );
                    if let Some(current) = self.current.borrow_mut().as_mut() {
                        current.answering = true;
                    }
                    let others: Vec<PathBuf> = plan
                        .steps()
                        .iter()
                        .filter(|step| step.conflict.is_none())
                        .filter_map(|step| step.source.clone())
                        .collect();
                    let scope = plan.scope();
                    let fileops = self.clone();
                    let answer_room = room.clone();
                    let done: Rc<dyn Fn(bool)> = Rc::new(move |delete| {
                        fileops.answer(id, Decisions::cancel_all());
                        if !delete {
                            crate::log!("fileops", "no room in the Trash: job {id} cancelled");
                            return;
                        }
                        crate::log!(
                            "fileops",
                            "permanent delete (no room in the Trash) after job {id}: {} item(s), {} bytes",
                            answer_room.paths.len(),
                            answer_room.needed
                        );
                        fileops.submit(
                            window,
                            Request::DeletePermanent {
                                paths: answer_room.paths.clone(),
                                scope,
                                helper: false,
                            },
                            false,
                            None,
                        );
                        if !others.is_empty() {
                            fileops.submit(
                                window,
                                Request::Trash {
                                    paths: others.clone(),
                                    scope,
                                },
                                false,
                                None,
                            );
                        }
                    });
                    match self.process.borrow().upgrade() {
                        Some(process) => process.fileop_no_room(window, id, &room, done),
                        None => done(false),
                    }
                } else if conflicts == 0 {
                    self.answer(id, Decisions::from_plan(&plan));
                } else if let Some(process) = self.process.borrow().upgrade() {
                    crate::log!("fileops", "{conflicts} conflict(s) need a decision");
                    if let Some(current) = self.current.borrow_mut().as_mut() {
                        current.answering = true;
                    }
                    let fileops = self.clone();
                    process.fileop_conflicts(
                        window,
                        id,
                        ConflictFlow::from_plan(&plan),
                        Box::new(move |decisions| fileops.answer(id, decisions)),
                    );
                } else {
                    self.answer(id, Decisions::new(Vec::new()));
                }
            }
            worker::WorkerEvent::Executing { id } => {
                if let Some(current) = self.current.borrow_mut().as_mut()
                    && current.id == id
                {
                    current
                        .executing
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            worker::WorkerEvent::Revoked {
                id,
                request,
                message,
            } => {
                let current = {
                    let mut slot = self.current.borrow_mut();
                    match slot.as_ref() {
                        Some(current) if current.id == id => slot.take(),
                        _ => None,
                    }
                };
                let Some(current) = current else {
                    return;
                };
                crate::log!(
                    "fileops",
                    "revoked job {id} ({}): {message}",
                    request.summary()
                );
                if let Some(process) = self.process.borrow().upgrade() {
                    process.fileop_revoked(current.window, id, &request, &message);
                }
                if matches!(request, Request::ExportArchiveEntries { .. }) {
                    self.resolve_export(id, Err(message));
                }
                self.start_next();
            }
            worker::WorkerEvent::SpaceShort { id, short } => {
                let (window, verb) = {
                    let mut slot = self.current.borrow_mut();
                    let Some(current) = slot.as_mut().filter(|current| current.id == id) else {
                        return;
                    };
                    current.answering = true;
                    let verb = if current.request.is_move() {
                        "move"
                    } else {
                        "copy"
                    };
                    (current.window, verb)
                };
                let fileops = self.clone();
                let done: Rc<dyn Fn(dialogs::SpaceAnswer)> = Rc::new(move |answer| match answer {
                    dialogs::SpaceAnswer::Continue => fileops.confirm_space(id),
                    dialogs::SpaceAnswer::Cancel => fileops.cancel_job(id),
                    dialogs::SpaceAnswer::OpenTrash => {
                        fileops.cancel_job(id);
                        if let Some(process) = fileops.process.borrow().upgrade() {
                            process.open_trash(window);
                        }
                    }
                });
                match self.process.borrow().upgrade() {
                    Some(process) => process.fileop_space_short(window, id, &short, verb, done),
                    None => done(dialogs::SpaceAnswer::Cancel),
                }
            }
            worker::WorkerEvent::Progress { id, progress } => {
                let (window, request, shown) = {
                    let mut current = self.current.borrow_mut();
                    let Some(current) = current.as_mut() else {
                        return;
                    };
                    if current.id != id {
                        return;
                    }
                    current.last = Some(progress);
                    (current.window, current.request.clone(), current.shown)
                };
                // P2br: a long job shows its drives filling or emptying.
                if let Some(process) = self.process.borrow().upgrade() {
                    process
                        .volumes()
                        .refresh_usage_throttled(crate::volumes::JOB_USAGE_REFRESH);
                }
                crate::log!(
                    "fileops",
                    "progress {}/{} items, {}/{} bytes",
                    progress.items_done,
                    progress.items_total,
                    progress.bytes_done,
                    progress
                        .bytes_total
                        .map(|total| total.to_string())
                        .unwrap_or_else(|| "?".to_string())
                );
                if shown {
                    let view = ProgressView::new(
                        OpKind::from_request(&request),
                        &progress,
                        self.waiting(),
                    );
                    if let Some(process) = self.process.borrow().upgrade() {
                        process.fileop_progress(window, id, Some(view));
                    }
                } else {
                    self.maybe_reveal();
                }
            }
            worker::WorkerEvent::Finished {
                id,
                request,
                plan,
                report,
            } => {
                let current = {
                    let mut slot = self.current.borrow_mut();
                    match slot.as_ref() {
                        Some(current) if current.id == id => slot.take(),
                        _ => None,
                    }
                };
                let Some(current) = current else {
                    return;
                };
                crate::log!(
                    "fileops",
                    "finished job {id} ({}): {}",
                    request.summary(),
                    report.lines().join(" | ")
                );
                let created = match &request {
                    Request::Compress { .. } => report
                        .items
                        .iter()
                        .find(|item| {
                            item.action == fm_core::fileops::Action::Compress
                                && item.outcome == fm_core::fileops::ItemOutcome::Done
                        })
                        .and_then(|item| item.target.clone())
                        .and_then(|target| {
                            let folder = target.parent()?.to_path_buf();
                            Some((folder, vec![target.file_name()?.to_os_string()]))
                        }),
                    Request::Extract { to, .. } => {
                        let names: Vec<std::ffi::OsString> = report
                            .items
                            .iter()
                            .filter(|item| {
                                item.action == fm_core::fileops::Action::Extract
                                    && item.outcome == fm_core::fileops::ItemOutcome::Done
                            })
                            .filter_map(|item| item.target.as_deref())
                            .filter_map(|target| target.file_name())
                            .map(std::ffi::OsStr::to_os_string)
                            .collect();
                        (!names.is_empty()).then(|| (to.clone(), names))
                    }
                    _ => None,
                };
                let opened = match &request {
                    Request::OpenArchiveEntry { .. } => report
                        .items
                        .iter()
                        .find(|item| {
                            item.action == fm_core::fileops::Action::Open
                                && item.outcome == fm_core::fileops::ItemOutcome::Done
                        })
                        .and_then(|item| item.target.clone()),
                    _ => None,
                };
                // P2bs: Make Mine and Continue's second half.
                if let Some((window, then)) = self.followups.borrow_mut().remove(&id) {
                    let all_done = !report.cancelled
                        && !report.items.is_empty()
                        && report
                            .items
                            .iter()
                            .all(|item| item.outcome == fm_core::fileops::ItemOutcome::Done);
                    if all_done {
                        crate::log!("fileops", "job {id} done; starting {}", then.summary());
                        let fileops = self.clone();
                        glib::idle_add_local_once(move || {
                            fileops.submit(window, then, false, None);
                        });
                    } else {
                        crate::log!(
                            "fileops",
                            "job {id} didn't finish every item; {} was not started",
                            then.summary()
                        );
                    }
                }
                if let Some(process) = self.process.borrow().upgrade() {
                    // P2br: done, cancelled or failed, the drives it touched
                    // have changed; re-read them all (one cheap query each).
                    process.volumes().refresh_usage();
                    process.fileop_finished(current.window, id, &request, &plan, &report);
                    let moved = progress::counts(&report).done > 0;
                    if current.clear_clipboard && moved {
                        process.fileop_clear_clipboard(current.window);
                    }
                    if let Some((folder, names)) = created {
                        reveal_created(&process, current.window, &folder, &names);
                    }
                    if let Some(copy) = opened {
                        process.archive_opened(current.window, &request, &copy);
                    }
                }
                if let Some(need) = report.password_need()
                    && current.authorization.is_none()
                {
                    let export_done = if matches!(request, Request::ExportArchiveEntries { .. }) {
                        self.export_done.borrow_mut().remove(&id)
                    } else {
                        None
                    };
                    self.prompt_password(
                        current.window,
                        id,
                        &request,
                        need,
                        current.clear_clipboard,
                        export_done,
                    );
                } else if matches!(request, Request::ExportArchiveEntries { .. }) {
                    self.resolve_export(id, export_outcome(&report));
                }
                self.start_next();
            }
            worker::WorkerEvent::AccessBlocked { id, blocked } => {
                let current = {
                    let mut slot = self.current.borrow_mut();
                    match slot.as_ref() {
                        Some(current) if current.id == id => slot.take(),
                        _ => None,
                    }
                };
                let Some(current) = current else {
                    return;
                };
                crate::log!(
                    "fileops",
                    "job {id} ({}) didn't start: {} problem(s) in {} item(s); nothing was written",
                    blocked.request.summary(),
                    blocked.problems(),
                    blocked.items.len()
                );
                if let Some(process) = self.process.borrow().upgrade() {
                    process.fileop_access_blocked(current.window, id, *blocked);
                }
                self.start_next();
            }
            worker::WorkerEvent::Refused {
                id,
                request,
                message,
                password_need,
            } => {
                let current = {
                    let mut slot = self.current.borrow_mut();
                    match slot.as_ref() {
                        Some(current) if current.id == id => slot.take(),
                        _ => None,
                    }
                };
                let Some(current) = current else {
                    return;
                };
                crate::log!(
                    "fileops",
                    "refused job {id} ({}): {message}",
                    request.summary()
                );
                if let Some(process) = self.process.borrow().upgrade() {
                    process.fileop_refused(current.window, id, &request, &message);
                }
                if let Some(need) = password_need
                    && current.authorization.is_none()
                {
                    let export_done = if matches!(request, Request::ExportArchiveEntries { .. }) {
                        self.export_done.borrow_mut().remove(&id)
                    } else {
                        None
                    };
                    self.prompt_password(
                        current.window,
                        id,
                        &request,
                        need,
                        current.clear_clipboard,
                        export_done,
                    );
                } else if matches!(request, Request::ExportArchiveEntries { .. }) {
                    self.resolve_export(id, Err(message.clone()));
                }
                self.start_next();
            }
            worker::WorkerEvent::DryRunReady { id, request, lines } => {
                let current = {
                    let mut slot = self.current.borrow_mut();
                    match slot.as_ref() {
                        Some(current) if current.id == id => slot.take(),
                        _ => None,
                    }
                };
                let Some(current) = current else {
                    return;
                };
                if let Some(process) = self.process.borrow().upgrade() {
                    crate::log!("fileops", "dry run job {id}: {}", lines.join(" | "));
                    process.fileop_dry_run(current.window, id, &request, &lines);
                }
                self.start_next();
            }
            worker::WorkerEvent::UndoState {
                summary,
                lines,
                steps,
            } => {
                crate::log!(
                    "fileops",
                    "undo stack: {}",
                    summary.clone().unwrap_or_else(|| "empty".to_string())
                );
                *self.undo_summary.borrow_mut() = summary;
                *self.undo_lines.borrow_mut() = Some(lines);
                *self.undo_steps.borrow_mut() = steps;
            }
        }
    }

    fn start_next(self: &Rc<Self>) {
        let next = self.queue.borrow_mut().pop_front();
        if let Some(job) = next {
            self.start(job);
        } else if self.current.borrow().is_none() {
            if self.inhibitor.borrow_mut().take().is_some() {
                crate::log!("fileops", "no job runs; shutdown no longer waits");
            }
            if let Some(process) = self.process.borrow().upgrade() {
                process.fileops_idle();
            }
        }
    }

    /// The running job, for the close question (P2bl/P2bn); `None` when
    /// nothing runs or waits.
    pub fn busy(&self) -> Option<BusyJob> {
        let current = self.current.borrow();
        let current = current.as_ref()?;
        let noun = match &current.request {
            Request::Copy { .. } => "copy",
            Request::Move { .. } => "move",
            Request::Trash { .. } => "move to the Trash",
            Request::Extract { .. } => "extraction",
            Request::Compress { .. } => "compression",
            Request::Restore { .. } => "restore",
            Request::ResumeJob { .. } => "resumed job",
            _ => "file operation",
        };
        let target = match &current.request {
            Request::Copy { to, .. } | Request::Move { to, .. } | Request::Extract { to, .. } => {
                Some(to.clone())
            }
            _ => None,
        };
        Some(BusyJob {
            id: current.id,
            noun,
            done: current
                .last
                .as_ref()
                .map(|progress| progress.bytes_done)
                .unwrap_or(0),
            total: current
                .last
                .as_ref()
                .and_then(|progress| progress.bytes_total),
            target,
            waiting: self.queue.borrow().len(),
        })
    }

    /// Cancel the running job and drop the waiting ones (Stop and Close).
    pub fn cancel_all(self: &Rc<Self>) {
        let dropped = self.queue.borrow_mut().drain(..).count();
        if dropped > 0 {
            crate::log!("fileops", "dropped {dropped} waiting job(s) on close");
        }
        self.cancel_current();
    }

    /// Ask for the archive's password, then run the same request again. A wrong
    /// password is forgotten first, so the dialog is not skipped by the old one.
    fn prompt_password(
        self: &Rc<Self>,
        window: WindowId,
        id: u64,
        request: &Request,
        need: fm_core::archive::PasswordProblem,
        clear_clipboard: bool,
        export_done: Option<ExportDone>,
    ) {
        let Some(archive) = archive_of(request) else {
            if let Some(done) = export_done {
                done(Err(cancel_message(request)));
            }
            return;
        };
        let Some(process) = self.process.borrow().upgrade() else {
            if let Some(done) = export_done {
                done(Err(cancel_message(request)));
            }
            return;
        };
        let wrong = matches!(need, fm_core::archive::PasswordProblem::Wrong { .. });
        if wrong {
            process.forget_archive_password(&archive);
        }
        let fileops = self.clone();
        let process_done = process.clone();
        let archive_done = archive.clone();
        let request_done = request.clone();
        let export_done = RefCell::new(export_done);
        process.prompt_archive_password(
            window,
            &archive,
            wrong,
            Rc::new(move |password| match password {
                Some(password) => {
                    process_done.remember_archive_password(&archive_done, password);
                    let new_id =
                        fileops.submit(window, request_done.clone(), clear_clipboard, None);
                    if let Some(done) = export_done.borrow_mut().take() {
                        fileops.export_done.borrow_mut().insert(new_id, done);
                    }
                    crate::log!(
                        "fileops",
                        "password accepted for {}; job {new_id} queued",
                        archive_done.display()
                    );
                }
                None => {
                    let message = cancel_message(&request_done);
                    if let Some(done) = export_done.borrow_mut().take() {
                        done(Err(message));
                    } else {
                        process_done.fileop_refused(window, id, &request_done, &message);
                    }
                }
            }),
        );
    }

    /// Hand one export job's result to the content provider that asked for it.
    fn resolve_export(&self, id: u64, outcome: Result<ExportFiles, String>) {
        if let Some(done) = self.export_done.borrow_mut().remove(&id) {
            crate::log!(
                "fileops",
                "export job {id}: {}",
                match &outcome {
                    Ok(files) => format!(
                        "{} file(s) in {}",
                        files.files.len(),
                        files.folder.display()
                    ),
                    Err(reason) => reason.clone(),
                }
            );
            done(outcome);
        }
    }

    /// Answer the plan the dialog was showing.
    pub fn answer(self: &Rc<Self>, id: u64, decisions: Decisions) {
        {
            let mut current = self.current.borrow_mut();
            let Some(current) = current.as_mut() else {
                return;
            };
            if current.id != id {
                return;
            }
            current.answering = false;
        }
        crate::log!(
            "fileops",
            "answer job {id}: {}",
            if decisions.is_cancelled() {
                "cancel".to_string()
            } else {
                "decisions ready".to_string()
            }
        );
        let _ = self
            .control
            .send(worker::WorkerMsg::Answer { id, decisions });
    }

    /// The destructive dialog returned Empty Trash. The worker revalidates
    /// the immutable plan before deleting anything.
    pub fn confirm_empty(self: &Rc<Self>, id: u64) {
        {
            let mut slot = self.current.borrow_mut();
            if let Some(current) = slot.as_mut()
                && current.id == id
            {
                current.answering = false;
            }
        }
        crate::log!("fileops", "confirmed empty trash job {id}");
        let _ = self.control.send(worker::WorkerMsg::ConfirmEmpty { id });
    }

    /// The destructive dialog returned Delete Permanently for the selected
    /// Trash items. The worker revalidates the immutable selected plan before
    /// deleting anything.
    /// The not-enough-space question returned Copy Anyway (P2bl).
    pub fn confirm_space(self: &Rc<Self>, id: u64) {
        if let Some(current) = self.current.borrow_mut().as_mut()
            && current.id == id
        {
            current.answering = false;
        }
        crate::log!("fileops", "job {id}: copy anyway, despite the space check");
        let _ = self.control.send(worker::WorkerMsg::ConfirmSpace { id });
    }

    pub fn confirm_selected(self: &Rc<Self>, id: u64) {
        {
            let mut slot = self.current.borrow_mut();
            if let Some(current) = slot.as_mut()
                && current.id == id
            {
                current.answering = false;
            }
        }
        crate::log!("fileops", "confirmed selected deletion job {id}");
        let _ = self.control.send(worker::WorkerMsg::ConfirmSelected { id });
    }

    /// Cancel the running job. Whatever finished stays done; the rest is
    /// reported as cancelled.
    pub fn cancel_current(self: &Rc<Self>) {
        let id = {
            let current = self.current.borrow();
            let Some(current) = current.as_ref() else {
                return;
            };
            current.cancellable.cancel();
            current.id
        };
        crate::log!("fileops", "cancelled job {id}");
        let _ = self.control.send(worker::WorkerMsg::Cancel { id });
    }

    /// Cancel one exact job. A page that leaves while its confirmation is open
    /// uses this so it never cancels another window's current job. A job that
    /// is not current is left alone rather than sending a `Cancel` the worker
    /// would skip while waiting for that job's answer.
    pub fn cancel_job(self: &Rc<Self>, id: u64) {
        let cancel = {
            let current = self.current.borrow();
            match current.as_ref() {
                Some(current) if current.id == id => {
                    current.cancellable.cancel();
                    true
                }
                _ => false,
            }
        };
        if !cancel {
            crate::log!(
                "fileops",
                "job {id} is no longer current; not cancelling it"
            );
            return;
        }
        crate::log!("fileops", "cancelled job {id}");
        let _ = self.control.send(worker::WorkerMsg::Cancel { id });
    }

    /// Drop queued agent work for one revoked generation and cancel the
    /// planning/waiting current job. A job whose worker already published the
    /// execution boundary is left to finish under its original policy.
    pub fn revoke_agent_work(&self, ticket: &Arc<GenerationTicket>) {
        let mut dropped = 0usize;
        {
            let mut queue = self.queue.borrow_mut();
            let before = queue.len();
            queue.retain(|job| {
                let revoked = job
                    .authorization
                    .as_ref()
                    .is_some_and(|auth| auth.same_cycle(ticket));
                if !revoked {
                    return true;
                }
                dropped += 1;
                false
            });
            if dropped > 0 {
                crate::log!(
                    "fileops",
                    "dropped {dropped} revoked queued job(s); {} remain",
                    before - dropped
                );
            }
        }
        let cancel = {
            let current = self.current.borrow();
            current.as_ref().and_then(|current| {
                let revoked = current
                    .authorization
                    .as_ref()
                    .is_some_and(|auth| auth.same_cycle(ticket));
                (revoked && !current.executing.load(std::sync::atomic::Ordering::SeqCst))
                    .then_some(current.id)
            })
        };
        if let Some(id) = cancel {
            crate::log!("fileops", "cancelling revoked job {id} before execution");
            let _ = self.control.send(worker::WorkerMsg::Cancel { id });
        }
    }

    /// Whether a running or queued operation has a source or destination under
    /// one mount root. It is a refusal before the volume service is asked to
    /// unmount; Gimbal never cancels the user's operation silently.
    pub fn touches_root(&self, root: &Path) -> bool {
        let current = self
            .current
            .borrow()
            .as_ref()
            .is_some_and(|current| request_touches_root(&current.request, root));
        if current {
            return true;
        }
        self.queue
            .borrow()
            .iter()
            .any(|job| request_touches_root(&job.request, root))
    }

    pub fn waiting(&self) -> usize {
        self.queue.borrow().len()
    }

    /// Whether another request may be queued without growing bookkeeping
    /// without bound. Agent callers turn a refusal into their own typed busy
    /// result rather than silently dropping work.
    pub fn can_accept(&self) -> bool {
        self.current.borrow().is_none() || self.waiting() < MAX_QUEUED_JOBS
    }

    /// The job the worker is running, if any.
    pub fn current_id(&self) -> Option<u64> {
        self.current.borrow().as_ref().map(|current| current.id)
    }

    pub fn undo_lines(&self) -> Vec<String> {
        self.undo_lines.borrow().clone().unwrap_or_default()
    }

    pub fn undo_summary(&self) -> Option<String> {
        self.undo_summary.borrow().clone()
    }

    pub fn baobab_available(&self) -> bool {
        self.baobab.get()
    }
}

/// The content provider's view of an export report: the copies it may hand
/// out, or the first sentence explaining why there are none.
pub(crate) fn export_outcome(report: &Report) -> Result<ExportFiles, String> {
    if report.cancelled {
        return Err("The export was cancelled.".to_string());
    }
    let mut files = Vec::new();
    let mut first_refusal = None;
    for item in &report.items {
        match &item.outcome {
            fm_core::fileops::ItemOutcome::Done => {
                if let Some(target) = &item.target {
                    files.push(target.clone());
                }
            }
            fm_core::fileops::ItemOutcome::Refused(reason)
            | fm_core::fileops::ItemOutcome::Failed(reason)
                if first_refusal.is_none() =>
            {
                first_refusal = Some(reason.clone());
            }
            _ => {}
        }
    }
    if files.is_empty() {
        return Err(
            first_refusal.unwrap_or_else(|| "Nothing could be handed to another app.".to_string())
        );
    }
    let folder = files[0].parent().map(Path::to_path_buf).unwrap_or_default();
    Ok(ExportFiles { folder, files })
}

/// Select and scroll to what a job just wrote, but only when the job's window
/// still shows the folder it landed in. If the user navigated away, leave the
/// new selection and scroll position alone.
/// The archive a request reads from, for the password dialog.
fn archive_of(request: &Request) -> Option<PathBuf> {
    match request {
        Request::Extract { archive, .. }
        | Request::OpenArchiveEntry { archive, .. }
        | Request::ExportArchiveEntries { archive, .. } => Some(archive.clone()),
        _ => None,
    }
}

/// What the status line says when the password dialog is cancelled.
fn cancel_message(request: &Request) -> String {
    match request {
        Request::OpenArchiveEntry { .. } => "Opening cancelled.".to_string(),
        _ => "Extraction cancelled.".to_string(),
    }
}

fn reveal_created(
    process: &Rc<Process>,
    window: WindowId,
    folder: &Path,
    names: &[std::ffi::OsString],
) {
    let Some(ui) = process.window(window) else {
        return;
    };
    if ui.focused_folder().as_deref() != Some(folder) {
        return;
    }
    process.selection_all(window, names);
    if names.iter().any(|name| ui.reveal_name(name)) {
        return;
    }
    // The job finishes before the folder's monitor lists the new files. The
    // selection is by name and lands when they do; the scroll is retried
    // briefly, and only while the window still shows that folder.
    let weak = Rc::downgrade(process);
    let folder = folder.to_path_buf();
    let names = names.to_vec();
    let tries = Cell::new(0u32);
    glib::timeout_add_local(Duration::from_millis(REVEAL_RETRY_MS), move || {
        let Some(process) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let Some(ui) = process.window(window) else {
            return glib::ControlFlow::Break;
        };
        if ui.focused_folder().as_deref() != Some(folder.as_path()) {
            return glib::ControlFlow::Break;
        }
        if names.iter().any(|name| ui.reveal_name(name)) {
            return glib::ControlFlow::Break;
        }
        tries.set(tries.get() + 1);
        if tries.get() >= REVEAL_RETRIES {
            crate::log!(
                "fileops",
                "the new item(s) in {} were not listed in time to scroll to",
                folder.display()
            );
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
}

/// How often, and how many times, the scroll to a new archive is retried
/// while the folder's monitor catches up (2 s in all).
const REVEAL_RETRY_MS: u64 = 100;
const REVEAL_RETRIES: u32 = 20;

fn request_touches_root(request: &Request, root: &Path) -> bool {
    match request {
        Request::Trash { paths, .. }
        | Request::DeletePermanent { paths, .. }
        | Request::TakeOwnership { paths, .. } => paths.iter().any(|path| path.starts_with(root)),
        Request::Copy { paths, to, .. } | Request::Move { paths, to, .. } => {
            paths.iter().any(|path| path.starts_with(root)) || to.starts_with(root)
        }
        Request::Rename { path, .. } => path.starts_with(root),
        Request::NewFolder { in_folder, .. } | Request::NewFile { in_folder, .. } => {
            in_folder.starts_with(root)
        }
        Request::Compress { paths, .. } => paths.iter().any(|path| path.starts_with(root)),
        Request::Extract { archive, to, .. } => archive.starts_with(root) || to.starts_with(root),
        Request::OpenArchiveEntry { archive, .. } => archive.starts_with(root),
        Request::ExportArchiveEntries { archive, .. } => archive.starts_with(root),
        Request::Restore { items } | Request::DeleteSelected { items } => items
            .iter()
            .filter_map(|item| item.original())
            .any(|path| path.starts_with(root)),
        Request::EmptyTrash => false,
        // An undo may move any path from the last operation, and a resume or
        // clean-up any path of the stopped job; refuse conservatively while
        // one is running.
        Request::Undo | Request::ResumeJob { .. } | Request::CleanUpJob { .. } => true,
    }
}

impl Drop for FileOps {
    fn drop(&mut self) {
        let _ = self.jobs.send(worker::WorkerMsg::Shutdown);
        let _ = self.control.send(worker::WorkerMsg::Shutdown);
    }
}

/// The small label beside a progress bar that shows [`progress::percent`]: fixed
/// width for "100%" and tabular figures, so the bar doesn't jump as the
/// digits change. Both progress rows (the folder page and the Trash) use it.
pub fn percent_label() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.add_css_class("gl-progress-percent");
    label.set_width_chars(4);
    label.set_xalign(1.0);
    label.set_valign(gtk::Align::Center);
    label
}

/// Show `text` in a [`percent_label`], hidden when it is empty.
pub fn set_percent(label: &gtk::Label, text: &str) {
    label.set_text(text);
    label.set_visible(!text.is_empty());
    label.update_property(&[gtk::accessible::Property::Description(text)]);
}
