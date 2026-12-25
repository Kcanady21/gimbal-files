// SPDX-License-Identifier: GPL-3.0-or-later
//! Process state: the one config, the workspace model, the session, the one
//! stylesheet and the open window UIs.
//!
//! Every model operation returns events; `apply_events` turns each event into
//! one UI update through [`crate::events::touch`]. A GTK window's activation
//! focuses its model window, and every header click or hotkey in a window
//! focuses that window before dispatching.

#[path = "update.rs"]
pub mod update;

#[path = "openwith.rs"]
pub mod openwith;

#[path = "properties.rs"]
pub mod properties;

use adw::prelude::*;
use fm_core::command::{Caller, CheckedCommand, Effect, Invocation, Outcome, Registry, Value};
use fm_core::config::{self, Change, ConfigFile, TitleBarMode, ViewMode};
use fm_core::fileops::{Decisions, Plan, Report, Request, TrashIdentity, TrashUri};
use fm_core::portals_conf;
use fm_core::preview::Selection;
use fm_core::session::{self, SessionProblem};
use fm_core::volumes::{DriveAction, RemovalFailureKind, RemovalStatus};
use fm_core::workspace::{Event, Heights, TabId, WindowId, Workspace};
use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use crate::commands;
use crate::dnd::{self, DropIntent};
use crate::fileops::menu::{path_arg, path_args};
use crate::fileops::{self, FileOps, ProgressView, clipboard, dialogs, menu as menus, progress};
use crate::folder::{ClickRequest, FolderView, is_hidden_name};
use crate::frame::WindowUi;
use crate::look::Look;
use crate::open::{OpenDecision, decision};
use crate::preview::CloseGuard;
use crate::save::{Debounce, SAVE_DELAY_MS, Saver};
#[cfg(test)]
use crate::search::SearchView;
use crate::trash::{PageRoute, back_consumes_history, route_on_trash_page};

/// Restart `xdg-desktop-portal.service` through the session bus's user
/// manager. Spawning `systemctl` is deliberately not done: the service is a
/// user unit, and the bus call is the same operation without a process.
struct SystemdRestarter;

impl portals_conf::Restarter for SystemdRestarter {
    fn restart(&self) -> Result<(), String> {
        let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
            .map_err(|error| format!("no session bus: {error}"))?;
        let parameters = ("xdg-desktop-portal.service", "replace").to_variant();
        connection
            .call_sync(
                Some("org.freedesktop.systemd1"),
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "RestartUnit",
                Some(&parameters),
                Some(glib::VariantTy::new("(o)").expect("valid signature")),
                gio::DBusCallFlags::NONE,
                5000,
                None::<&gio::Cancellable>,
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// The bus name the portal backend installs as, which the session bus's
/// activatable list must carry for the Settings row to say Gimbal.
const GIMBAL_PORTAL_BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.gimbal";

/// Everything the Open and Save dialogs state is read from, minus the
/// session bus's answer. The file reads are small and stay synchronous; the
/// bus call blocks for up to a second and runs asynchronously instead
/// (P2aw).
struct ChooserParts {
    disk_installed: bool,
    chain: Vec<String>,
    available: Vec<String>,
    pending_restart: bool,
}

fn file_chooser_parts() -> ChooserParts {
    let locations = portals_conf::Locations::from_environment();
    let desktops = portals_conf::current_desktops();
    let dirs = portals_conf::portal_dirs();
    let disk_installed = portals_conf::gimbal_portal_installed(&dirs);
    let available = portals_conf::installed_backends(&dirs);
    let files = portals_conf::config_files(
        &desktops,
        &locations.config_home,
        &locations.config_dirs,
        &locations.data_dirs,
    );
    let chain = portals_conf::effective_chain(&files, &available);
    ChooserParts {
        disk_installed,
        chain,
        available,
        pending_restart: portals_conf::restart_pending(),
    }
}

/// The Settings row's state for an `installed` verdict, from the injected
/// parts. Pure, so each `Health` state is testable: the synchronous path it
/// replaces passed `bus_lists_gimbal()` inside `installed`, and so does the
/// asynchronous path through its injected bus answer (P2aw).
fn file_chooser_health_with(parts: &ChooserParts, installed: bool) -> portals_conf::Health {
    portals_conf::health(
        installed,
        &parts.chain,
        &parts.available,
        parts.pending_restart,
    )
}

/// Whether the bus's activatable list starts Gimbal's portal backend on
/// demand. Pure over the reply, so the async path can be tested with a
/// chosen list.
fn bus_list_has_gimbal(activatable: &[String]) -> bool {
    activatable
        .iter()
        .any(|name| name == GIMBAL_PORTAL_BUS_NAME)
}

/// Fill every open Settings row in with the full state, from the files and
/// the bus's injected answer (P2aw).
fn fill_file_chooser_status(process: &Rc<Process>, listed_on_bus: bool) {
    let parts = file_chooser_parts();
    let health = file_chooser_health_with(&parts, parts.disk_installed && listed_on_bus);
    for ui in process.windows.borrow().values() {
        ui.header().refresh_file_chooser_status(&health);
    }
}

pub struct Process {
    application: Option<adw::Application>,
    pub config: Rc<RefCell<ConfigFile>>,
    pub look: Option<Rc<Look>>,
    workspace: RefCell<Workspace>,
    windows: RefCell<BTreeMap<WindowId, Rc<WindowUi>>>,
    /// Every live folder grid. The hidden-files switch re-decides each
    /// view's filter in place; the weaks make a closed window or split tile
    /// harmless, and every pass prunes them.
    folder_views: RefCell<Vec<Weak<FolderView>>>,
    session_path: Option<PathBuf>,
    saver: Saver,
    save_source: RefCell<Option<glib::SourceId>>,
    debounce: Cell<Debounce>,
    preserve_bad: Cell<bool>,
    fileops: RefCell<Option<Rc<FileOps>>>,
    /// The session was empty, so `restore_session` opened a home tab that no
    /// one asked for. The first command-line open may reuse it (P2l item 5).
    fresh_home: Cell<bool>,
    /// A spring-loaded tab focuses the model without rebuilding the header,
    /// which would unparent the pill the drag is over.
    suppress_header: Cell<bool>,
    /// The typed Trash identities frozen when the item-menu Delete Permanently
    /// was clicked. It is taken once, before the worker starts.
    pending_trash_delete: RefCell<Option<Vec<TrashIdentity>>>,
    /// The grid widget whose item menu is open. The no-argument
    /// `file.open-with` handler anchors its submenu here after the item menu
    /// has closed.
    openwith_anchor: RefCell<Option<gtk::Widget>>,
    quit: RefCell<QuitCoordinator>,
    /// The local automation listener and its bounded job history. The Settings
    /// switch is the only path that changes it; agents cannot.
    pub(crate) agent: RefCell<crate::agent::AgentRuntime>,
    agent_poll: RefCell<Option<glib::SourceId>>,
    /// The notice-only daily update check: its loaded state, install kind,
    /// last result and the one background check in flight.
    update: RefCell<Option<update::UpdateRuntime>>,
    /// One parsed table of contents per recently opened archive, keyed by
    /// the archive's path, size and mtime (P2bd). Moving between folders in
    /// one archive never re-reads it.
    archive_cache: Rc<crate::folder::archive::Cache>,
    /// Passwords the user unlocked in this process, keyed by archive path,
    /// size and mtime. Never written to disk, and shared with the file-op
    /// worker so a job can read one without it entering a request.
    archive_passwords: Arc<fm_core::archive::PasswordStore>,
    /// The file-job id the handler just queued, read by the socket bridge.
    command_job: Cell<Option<u64>>,
    /// A bridge job token reserved before an asynchronous handler (clipboard
    /// paste) starts. The handler binds it once the file-op worker accepts.
    reserved_job: RefCell<Option<String>>,
    /// Authorization for exactly the handler dispatch now running. The bridge
    /// sets it from the accepted generation, never from job history.
    pending_authorization: RefCell<Option<crate::agent::JobAuthorization>>,
    /// Socket runs parked on the bounded filesystem pool.
    pending_runs: RefCell<HashMap<u64, crate::agent::PendingRun>>,
    next_work_id: Cell<u64>,
    /// The filesystem worker's resolved `nav.go` target, consumed by the real
    /// command handler instead of a GTK-thread `exists()` call. Search
    /// activation adds the exact text the registry validated and the caller it
    /// is trusted for, so the payload can never replace a different command.
    pending_nav: RefCell<Option<PendingNav>>,
    /// The first real model failure in the current command dispatch.
    last_failure: RefCell<Option<String>>,
    /// Process-wide search sessions and the fixed two-worker pool.
    search: Rc<crate::search::SearchRuntime>,
    search_poll: RefCell<Option<glib::SourceId>>,
    /// True while the search timer's own callback is draining events, so a
    /// close from inside it cannot remove the source that is currently firing.
    search_in_poll: Cell<bool>,
    /// The injectable clipboard reader. Production uses the GTK clipboard;
    /// tests can pause or fail a read without touching Kyle's clipboard.
    clipboard_reader: Rc<dyn crate::fileops::clipboard::Reader>,
    /// The process-wide GIO volume inventory, mount requests and usage
    /// queries. Every window reads this one service.
    volumes: RefCell<Rc<crate::volumes::Volumes>>,
    /// Mount roots the volume listener saw on its previous notification. A
    /// root that vanishes relocates every tab and tile under it.
    known_mount_roots: RefCell<HashSet<PathBuf>>,
    /// The GVfs administrator mount is asked for once per session. It lives
    /// until logout; Gimbal never unmounts it.
    admin_mounted: Cell<bool>,
    /// This process is the file-chooser picker (P2am). It has no session
    /// file, no agent socket, no update runtime and no `WindowUi`; its windows
    /// are built by `crate::portal::picker` and accept only the picker's
    /// command allowlist.
    portal: bool,
    /// Holds the application while a job finishes after its last window
    /// closed (P2bn's Keep Running).
    keep_running: RefCell<Option<gio::ApplicationHoldGuard>>,
    /// The close question was answered Keep Running for this close.
    keep_requested: Cell<bool>,
    /// The close question was answered; the next close goes ahead.
    job_close_answered: Cell<bool>,
    /// The last finished job's summary, for Keep Running's notification.
    last_job_summary: RefCell<Option<String>>,
    /// Headless bridge tests skip GTK window construction and session saves.
    headless: bool,
    /// Test seam for the Trash page's contextual refusal. Production always
    /// reads the real window's page state.
    #[cfg(test)]
    trash_pages: RefCell<BTreeSet<WindowId>>,
    /// Test seam: how many `nav.go` dispatches consumed trusted native-path
    /// evidence after registry validation.
    #[cfg(test)]
    native_nav_evidence_uses: Cell<usize>,
    /// Test seam for a dirty preview in a headless process, where no GTK
    /// PreviewPanel exists. Production reads the real panels only.
    #[cfg(test)]
    dirty_preview_overrides: RefCell<Vec<(WindowId, PathBuf, String)>>,
}

/// Trusted out-of-band navigation evidence. `expected` and `caller` are set for
/// search activation: the handler only uses the payload when the registry
/// accepted exactly this text path for exactly this caller. The existing
/// worker evidence for the agent leaves both unset, preserving its behaviour.
struct PendingNav {
    expected: Option<String>,
    caller: Option<Caller>,
    folder: PathBuf,
    select: Option<OsString>,
}

impl PendingNav {
    fn matches(&self, caller: Caller, command: &CheckedCommand) -> bool {
        match (&self.expected, self.caller) {
            (Some(expected), Some(expected_caller)) => {
                expected_caller == caller
                    && matches!(command.get("path"), Some(Value::Path(path)) if path.to_str() == Some(expected.as_str()))
            }
            _ => true,
        }
    }
}

/// The production preflight: refuse when Gimbal itself would keep the drive
/// busy, otherwise release every handle it holds under that mount root.
struct ProcessDriveGate {
    process: std::rc::Weak<Process>,
}

impl crate::volumes::DriveGate for ProcessDriveGate {
    fn before_removal(
        &self,
        window: WindowId,
        root: &Path,
        label: &str,
        action: DriveAction,
    ) -> Result<(), String> {
        match self.process.upgrade() {
            Some(process) => process.before_drive_removal(window, root, label, action),
            None => Ok(()),
        }
    }
}

/// One active Quit request. Every window with an unsaved buffer or an active
/// save is rechecked before the application may leave. Each request carries an
/// id so a callback from a cancelled or superseded attempt is a no-op.
#[derive(Default)]
struct QuitCoordinator {
    active: Option<u64>,
    next_request: u64,
    handled: BTreeSet<(WindowId, fm_core::preview::EditorIdentity)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuitStep {
    Inactive,
    Finish,
    Prompt { window: WindowId },
}

impl QuitCoordinator {
    fn begin(&mut self) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        self.next_request = self.next_request.wrapping_add(1);
        self.active = Some(self.next_request);
        self.handled.clear();
        Some(self.next_request)
    }

    fn cancel(&mut self, request: u64) {
        if self.active == Some(request) {
            self.active = None;
            self.handled.clear();
        }
    }

    fn is_active(&self, request: u64) -> bool {
        self.active == Some(request)
    }

    /// Pick the next window that needs an answer. Saving windows are always
    /// prompted so their continuation binds to the in-flight job. A handled
    /// document is asked again only after its buffer identity changes.
    fn next(
        &mut self,
        request: u64,
        windows: &[(WindowId, Option<fm_core::preview::EditorActivity>)],
    ) -> QuitStep {
        if !self.is_active(request) {
            return QuitStep::Inactive;
        }
        if let Some((id, activity)) = windows.iter().find_map(|(id, activity)| {
            activity
                .as_ref()
                .filter(|activity| activity.saving)
                .map(|activity| (*id, activity))
        }) {
            self.handled.insert((id, activity.identity.clone()));
            return QuitStep::Prompt { window: id };
        }
        if let Some((id, activity)) = windows.iter().find_map(|(id, activity)| {
            activity
                .as_ref()
                .filter(|activity| {
                    activity.dirty && !self.handled.contains(&(*id, activity.identity.clone()))
                })
                .map(|activity| (*id, activity))
        }) {
            self.handled.insert((id, activity.identity.clone()));
            return QuitStep::Prompt { window: id };
        }
        // A handled document that is still dirty was not actually resolved;
        // ask again rather than quitting over it.
        if let Some((id, activity)) = windows.iter().find_map(|(id, activity)| {
            activity
                .as_ref()
                .filter(|activity| activity.dirty)
                .map(|activity| (*id, activity))
        }) {
            self.handled.insert((id, activity.identity.clone()));
            return QuitStep::Prompt { window: id };
        }
        QuitStep::Finish
    }
}

impl Process {
    /// Build the process state and restore the session. Called on the first
    /// activation or open, once per process.
    pub fn start(application: &adw::Application) -> Rc<Self> {
        let process = Self::assemble(
            Some(application.clone()),
            session::default_session_path(),
            false,
        );
        let fileops = FileOps::new(&process);
        *process.fileops.borrow_mut() = Some(fileops);
        process.install_volume_wiring();
        let weak = Rc::downgrade(&process);
        process.search.set_wake(move || {
            if let Some(process) = weak.upgrade() {
                process.ensure_search_poll();
            }
        });
        process.restore_session();
        process.drop_restored_hidden_selection();
        crate::agent::start_if_enabled(&process);
        update::start(&process);
        let weak = Rc::downgrade(&process);
        let poll = glib::timeout_add_local(crate::agent::POLL, move || match weak.upgrade() {
            Some(process) => crate::agent::poll(&process),
            None => glib::ControlFlow::Break,
        });
        *process.agent_poll.borrow_mut() = Some(poll);
        process
    }

    /// The picker process (`--portal`). Same config, look, volume inventory and
    /// file-op worker as the main app, but no session file (so nothing is ever
    /// saved), no session restore, no agent poll or socket, no update runtime
    /// and no FileManager1. Its windows are built by `crate::portal::picker`.
    pub fn portal(application: &adw::Application) -> Rc<Self> {
        let process = Self::assemble(Some(application.clone()), None, true);
        let fileops = FileOps::new(&process);
        *process.fileops.borrow_mut() = Some(fileops);
        process.install_volume_wiring();
        process.seed_recent_from_session();
        process
    }

    /// The fields both processes share. `session_path` is `None` for the
    /// picker; `portal` switches the few behaviours that differ.
    fn assemble(
        application: Option<adw::Application>,
        session_path: Option<PathBuf>,
        portal: bool,
    ) -> Rc<Self> {
        let path = config::default_config_path().unwrap_or_else(|| {
            crate::log!(
                "config",
                "no config path (HOME is unset); using a relative file and defaults"
            );
            PathBuf::from("gimbal-files-config.toml")
        });
        if path.is_file() {
            crate::log!("config", "reading {}", path.display());
        } else {
            crate::log!(
                "config",
                "{} does not exist; defaults apply",
                path.display()
            );
        }
        let (config_file, problems) = ConfigFile::load(&path);
        for problem in problems {
            crate::log!("config", "{problem}");
        }
        let config = config_file.config().clone();
        let scale = config.look.base * config.look.scale;
        let opacity = config.look.opacity;
        let font = Some(config.look.font.clone()).filter(|font| !font.is_empty());
        crate::log!(
            "config",
            "scale {:.2} (base {:.2}), opacity {:.2}, font {:?}, left collapsed {} width {}, right collapsed {} width {}",
            config.look.scale,
            config.look.base,
            config.look.opacity,
            config.look.font,
            config.sidebars.left.collapsed,
            config.sidebars.left.width,
            config.sidebars.right.collapsed,
            config.sidebars.right.width,
        );

        let look = Look::new(scale, opacity, font);
        let workspace = Workspace::with_home(config.home.clone());
        let volumes = crate::volumes::Volumes::production();
        let known_mount_roots = mounted_roots(&volumes);
        let process_tag = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        );
        Rc::new(Self {
            application,
            config: Rc::new(RefCell::new(config_file)),
            look: Some(look),
            workspace: RefCell::new(workspace),
            windows: RefCell::new(BTreeMap::new()),
            folder_views: RefCell::new(Vec::new()),
            session_path,
            saver: Saver::new(),
            save_source: RefCell::new(None),
            debounce: Cell::new(Debounce::new(SAVE_DELAY_MS)),
            preserve_bad: Cell::new(false),
            fileops: RefCell::new(None),
            fresh_home: Cell::new(false),
            suppress_header: Cell::new(false),
            pending_trash_delete: RefCell::new(None),
            openwith_anchor: RefCell::new(None),
            quit: RefCell::new(QuitCoordinator::default()),
            agent: RefCell::new(crate::agent::AgentRuntime::new(process_tag)),
            agent_poll: RefCell::new(None),
            update: RefCell::new(None),
            archive_cache: Rc::new(crate::folder::archive::Cache::new()),
            archive_passwords: Arc::new(fm_core::archive::PasswordStore::new()),
            command_job: Cell::new(None),
            reserved_job: RefCell::new(None),
            pending_authorization: RefCell::new(None),
            pending_runs: RefCell::new(HashMap::new()),
            next_work_id: Cell::new(0),
            pending_nav: RefCell::new(None),
            last_failure: RefCell::new(None),
            search: Rc::new(crate::search::SearchRuntime::production()),
            search_poll: RefCell::new(None),
            search_in_poll: Cell::new(false),
            clipboard_reader: Rc::new(crate::fileops::clipboard::SystemReader),
            volumes: RefCell::new(volumes),
            known_mount_roots: RefCell::new(known_mount_roots),
            admin_mounted: Cell::new(false),
            portal,
            keep_running: RefCell::new(None),
            keep_requested: Cell::new(false),
            job_close_answered: Cell::new(false),
            last_job_summary: RefCell::new(None),
            headless: false,
            #[cfg(test)]
            trash_pages: RefCell::new(BTreeSet::new()),
            #[cfg(test)]
            native_nav_evidence_uses: Cell::new(0),
            #[cfg(test)]
            dirty_preview_overrides: RefCell::new(Vec::new()),
        })
    }

    /// The picker reads the main session file once, only for the Recent
    /// Directories section. Its windows are not restored and nothing is ever
    /// written back.
    fn seed_recent_from_session(self: &Rc<Self>) {
        let Some(path) = session::default_session_path() else {
            return;
        };
        let home = self.home();
        let (stored, problems) = session::load(&path, &home, session_location_exists);
        for problem in problems {
            crate::log!("session", "picker: {problem}");
        }
        self.workspace.borrow_mut().recent_dirs = stored.recent_dirs;
        crate::log!(
            "session",
            "picker: {} recent folder(s) from {}",
            self.workspace.borrow().recent_dirs.len(),
            path.display()
        );
    }

    /// A headless process for bridge tests: no GTK windows, no session file
    /// and an injected clipboard reader. Production routing, the registry and
    /// the real file-op worker remain the same.
    #[cfg(test)]
    pub(crate) fn headless(
        config_path: PathBuf,
        home: PathBuf,
        clipboard_reader: Rc<dyn crate::fileops::clipboard::Reader>,
    ) -> Rc<Self> {
        Self::headless_with_search(
            config_path,
            home,
            clipboard_reader,
            Rc::new(crate::search::SearchRuntime::production()),
        )
    }

    #[cfg(test)]
    pub(crate) fn headless_with_search(
        config_path: PathBuf,
        home: PathBuf,
        clipboard_reader: Rc<dyn crate::fileops::clipboard::Reader>,
        search: Rc<crate::search::SearchRuntime>,
    ) -> Rc<Self> {
        Self::headless_parts(config_path, home, clipboard_reader, search, None)
    }

    #[cfg(test)]
    pub(crate) fn headless_with_session(
        config_path: PathBuf,
        home: PathBuf,
        clipboard_reader: Rc<dyn crate::fileops::clipboard::Reader>,
        session_path: PathBuf,
    ) -> Rc<Self> {
        Self::headless_parts(
            config_path,
            home,
            clipboard_reader,
            Rc::new(crate::search::SearchRuntime::production()),
            Some(session_path),
        )
    }

    #[cfg(test)]
    fn headless_parts(
        config_path: PathBuf,
        home: PathBuf,
        clipboard_reader: Rc<dyn crate::fileops::clipboard::Reader>,
        search: Rc<crate::search::SearchRuntime>,
        session_path: Option<PathBuf>,
    ) -> Rc<Self> {
        Self::headless_mode(
            config_path,
            home,
            clipboard_reader,
            search,
            session_path,
            false,
        )
    }

    /// The picker's routing without GTK: `portal` is the only difference from
    /// an ordinary headless process.
    #[cfg(test)]
    pub(crate) fn headless_portal(
        config_path: PathBuf,
        home: PathBuf,
        session_path: Option<PathBuf>,
    ) -> Rc<Self> {
        Self::headless_mode(
            config_path,
            home,
            Rc::new(crate::fileops::clipboard::SystemReader),
            Rc::new(crate::search::SearchRuntime::production()),
            session_path,
            true,
        )
    }

    #[cfg(test)]
    fn headless_mode(
        config_path: PathBuf,
        home: PathBuf,
        clipboard_reader: Rc<dyn crate::fileops::clipboard::Reader>,
        search: Rc<crate::search::SearchRuntime>,
        session_path: Option<PathBuf>,
        portal: bool,
    ) -> Rc<Self> {
        let (config_file, _problems) = ConfigFile::load(&config_path);
        let known_mount_roots = HashSet::new();
        let process = Rc::new(Self {
            application: None,
            config: Rc::new(RefCell::new(config_file)),
            look: None,
            workspace: RefCell::new(Workspace::with_home(home)),
            windows: RefCell::new(BTreeMap::new()),
            folder_views: RefCell::new(Vec::new()),
            session_path,
            saver: Saver::new(),
            save_source: RefCell::new(None),
            debounce: Cell::new(Debounce::new(SAVE_DELAY_MS)),
            preserve_bad: Cell::new(false),
            fileops: RefCell::new(None),
            fresh_home: Cell::new(false),
            suppress_header: Cell::new(false),
            pending_trash_delete: RefCell::new(None),
            openwith_anchor: RefCell::new(None),
            quit: RefCell::new(QuitCoordinator::default()),
            agent: RefCell::new(crate::agent::AgentRuntime::new("test".to_string())),
            agent_poll: RefCell::new(None),
            update: RefCell::new(Some(update::UpdateRuntime::idle())),
            archive_cache: Rc::new(crate::folder::archive::Cache::new()),
            archive_passwords: Arc::new(fm_core::archive::PasswordStore::new()),
            command_job: Cell::new(None),
            reserved_job: RefCell::new(None),
            pending_authorization: RefCell::new(None),
            pending_runs: RefCell::new(HashMap::new()),
            next_work_id: Cell::new(0),
            pending_nav: RefCell::new(None),
            last_failure: RefCell::new(None),
            search,
            search_poll: RefCell::new(None),
            search_in_poll: Cell::new(false),
            clipboard_reader,
            volumes: RefCell::new(crate::volumes::Volumes::new(Rc::new(
                crate::volumes::HeadlessBackend,
            ))),
            known_mount_roots: RefCell::new(known_mount_roots),
            admin_mounted: Cell::new(false),
            portal,
            keep_running: RefCell::new(None),
            keep_requested: Cell::new(false),
            job_close_answered: Cell::new(false),
            last_job_summary: RefCell::new(None),
            headless: true,
            trash_pages: RefCell::new(BTreeSet::new()),
            native_nav_evidence_uses: Cell::new(0),
            #[cfg(test)]
            dirty_preview_overrides: RefCell::new(Vec::new()),
        });
        let fileops = FileOps::new_manual(&process);
        *process.fileops.borrow_mut() = Some(fileops);
        process.install_volume_wiring();
        let weak = Rc::downgrade(&process);
        process.search.set_wake(move || {
            if let Some(process) = weak.upgrade() {
                process.ensure_search_poll();
            }
        });
        process
    }

    #[cfg(test)]
    pub(crate) fn seed_window(self: &Rc<Self>, folder: PathBuf) -> WindowId {
        let events = self
            .workspace
            .borrow_mut()
            .window_new(Some(folder))
            .expect("test window");
        let id = events
            .iter()
            .find_map(|event| match event {
                Event::WindowOpened(id) => Some(*id),
                _ => None,
            })
            .expect("window id");
        self.apply_events(&events);
        id
    }

    #[cfg(test)]
    pub(crate) fn seed_admin_tab(self: &Rc<Self>, window: WindowId, folder: PathBuf) -> TabId {
        let events = self
            .workspace
            .borrow_mut()
            .tab_new_admin(folder)
            .expect("test administrator tab");
        let id = events
            .iter()
            .find_map(|event| match event {
                Event::TabAdded { tab, .. } => Some(*tab),
                _ => None,
            })
            .expect("tab id");
        self.apply_events(&events);
        let _ = window;
        id
    }

    #[cfg(test)]
    pub(crate) fn focus_window_for_tests(self: &Rc<Self>, id: WindowId) {
        let events = self.workspace.borrow_mut().focus_window(id).expect("focus");
        self.apply_events(&events);
    }

    #[cfg(test)]
    pub(crate) fn mark_trash_for_tests(&self, id: WindowId) {
        self.trash_pages.borrow_mut().insert(id);
    }

    #[cfg(test)]
    pub(crate) fn close_window_for_tests(self: &Rc<Self>, id: WindowId) {
        let _ = self.workspace.borrow_mut().focus_window(id);
        let result = self.workspace.borrow_mut().window_close();
        if let Ok(events) = result {
            self.apply_events(&events);
        }
    }

    #[cfg(test)]
    pub(crate) fn install_fileops_with_pause(self: &Rc<Self>, pause: crate::fileops::WorkerPause) {
        *self.fileops.borrow_mut() = Some(FileOps::with_pause(self, pause));
    }

    /// The config file this process reads and saves.
    pub fn config_path(&self) -> PathBuf {
        self.config.borrow().path().to_path_buf()
    }

    pub fn agent_status(&self) -> crate::agent::AgentStatus {
        crate::agent::status(self)
    }

    #[cfg(test)]
    fn trash_active_for_test(&self, window: WindowId) -> bool {
        self.trash_pages.borrow().contains(&window)
    }

    #[cfg(not(test))]
    fn trash_active_for_test(&self, _window: WindowId) -> bool {
        false
    }

    /// Whether a dirty/saving preview or close prompt needs a human answer.
    /// Socket clients cannot answer it in V1.
    pub fn user_prompt_pending(&self) -> bool {
        prompt_pending(
            self.windows
                .borrow()
                .values()
                .map(|ui| (ui.header().dialogs_open(), ui.preview().activity())),
        )
    }

    /// Push the shared listener state into every open Settings submenu.
    pub fn refresh_agent_status_all(&self) {
        let status = self.agent_status();
        for ui in self.windows.borrow().values() {
            ui.header().refresh_agent_status(&status);
        }
    }

    pub fn refresh_filemanager1_status_all(&self) {
        let status = crate::filemanager1::status();
        for ui in self.windows.borrow().values() {
            ui.header().refresh_filemanager1_status(&status);
        }
    }

    /// Push the current Open and Save dialogs state into every open Settings
    /// popover. The file is the truth: a hand edit shows correctly. The bus
    /// call runs asynchronously (P2aw): the row shows "Checking…" until the
    /// answer fills it in, in this window and every other one.
    pub fn refresh_file_chooser_status_all(self: &Rc<Self>) {
        let parts = file_chooser_parts();
        let disk_health = file_chooser_health_with(&parts, parts.disk_installed);
        if matches!(disk_health, portals_conf::Health::NotInstalled) {
            // The `.portal` files are missing; no bus answer can change that,
            // so the row never says "Checking…".
            for ui in self.windows.borrow().values() {
                ui.header().refresh_file_chooser_status(&disk_health);
            }
            return;
        }
        for ui in self.windows.borrow().values() {
            ui.header().refresh_file_chooser_checking(&disk_health);
        }
        let process = self.clone();
        gio::bus_get(
            gio::BusType::Session,
            None::<&gio::Cancellable>,
            move |result| {
                let listed = match result {
                    Ok(connection) => {
                        let process = process.clone();
                        connection.call(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "ListActivatableNames",
                            None::<&glib::Variant>,
                            Some(glib::VariantTy::new("(as)").expect("valid signature")),
                            gio::DBusCallFlags::NONE,
                            1000,
                            None::<&gio::Cancellable>,
                            move |reply: Result<glib::Variant, glib::Error>| {
                                let listed = match reply {
                                    Ok(reply) => reply
                                        .get::<(Vec<String>,)>()
                                        .map(|(names,)| bus_list_has_gimbal(&names))
                                        .unwrap_or(false),
                                    Err(error) => {
                                        crate::log!(
                                            "portals",
                                            "ListActivatableNames failed: {error}"
                                        );
                                        // The same text the synchronous path
                                        // showed when the bus could not be asked.
                                        false
                                    }
                                };
                                fill_file_chooser_status(&process, listed);
                            },
                        );
                        return;
                    }
                    Err(error) => {
                        crate::log!("portals", "no session bus to ask about Gimbal: {error}");
                        // The same text the synchronous path showed when the bus
                        // could not be asked.
                        false
                    }
                };
                fill_file_chooser_status(&process, listed);
            },
        );
    }

    /// The Settings row's state from the files alone, read fresh every time.
    /// The session-bus answer arrives separately (P2aw).
    pub fn file_chooser_health_without_bus(&self) -> portals_conf::Health {
        let parts = file_chooser_parts();
        file_chooser_health_with(&parts, parts.disk_installed)
    }

    /// `integration.set-file-chooser`: write or remove the user's portals
    /// line, then restart the frontend. It never touches config.toml, so it is
    /// handled here rather than through `config::change_for`.
    fn set_file_chooser(self: &Rc<Self>, enabled: bool) -> Outcome {
        let locations = portals_conf::Locations::from_environment();
        let desktops = portals_conf::current_desktops();
        let result = if enabled {
            portals_conf::enable(&desktops, &locations, &SystemdRestarter)
        } else {
            portals_conf::disable(&desktops, &locations, &SystemdRestarter)
        };
        match result {
            Ok(applied) => {
                match &applied.restart_error {
                    Some(error) => crate::log!(
                        "portals",
                        "the config is saved but the portal did not restart: {error}"
                    ),
                    None => crate::log!(
                        "portals",
                        "Open and Save dialogs are now {}",
                        if enabled { "Gimbal" } else { "not Gimbal" }
                    ),
                }
                self.refresh_file_chooser_status_all();
                Outcome::Done
            }
            Err(error) => {
                crate::log!("portals", "{error}");
                Outcome::Failed(error.to_string())
            }
        }
    }

    /// The `[view] show_hidden` setting, straight from the one config.
    pub fn show_hidden(&self) -> bool {
        self.config.borrow().config().view.show_hidden
    }

    /// The app-wide `[view] mode`, straight from the one config.
    pub(crate) fn view_mode(&self) -> ViewMode {
        self.config.borrow().config().view.mode
    }

    /// Apply a mode change from any caller to every live view, then sync every
    /// window's header toggle. The file chooser reads it through the same
    /// registered views and never writes it back.
    fn apply_view_mode(self: &Rc<Self>, mode: ViewMode) {
        let views = self.live_folder_views();
        for view in &views {
            view.set_view_mode(mode);
        }
        crate::log!(
            "view",
            "mode is now {} in {} view(s)",
            mode.as_str(),
            views.len()
        );
        let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
        for ui in windows {
            ui.header().refresh_view_mode(mode);
        }
    }

    /// A restored session may name a hidden item in a selection: it was saved
    /// while hidden files were shown, and the setting changed before this
    /// start (the config edited by hand, or a defaults file). With hidden
    /// files off, drop those names now, so Delete, Cut or Move can never act
    /// on an item the user cannot see.
    fn drop_restored_hidden_selection(self: &Rc<Self>) {
        if self.show_hidden() {
            return;
        }
        let (dropped, events) = {
            let mut workspace = self.workspace.borrow_mut();
            workspace.selection_drop_hidden(|name| is_hidden_name(Path::new(name)))
        };
        if dropped == 0 {
            return;
        }
        crate::log!(
            "hidden",
            "the restored session selected {dropped} hidden item(s); deselected them"
        );
        self.apply_events(&events);
        for event in &events {
            if let Event::SelectionChanged { window } = event {
                self.sync_preview_user(*window);
            }
        }
        self.schedule_save();
    }

    /// Note one live folder grid, so a hidden-files change reaches every
    /// window, tab and split tile without walking the widget tree.
    pub(crate) fn register_folder_view(&self, view: &Rc<FolderView>) {
        let mut views = self.folder_views.borrow_mut();
        views.retain(|weak| weak.upgrade().is_some());
        views.push(Rc::downgrade(view));
    }

    /// The live grids, with the dead ones pruned.
    fn live_folder_views(&self) -> Vec<Rc<FolderView>> {
        let mut slots = self.folder_views.borrow_mut();
        let live: Vec<Rc<FolderView>> = slots.iter().filter_map(Weak::upgrade).collect();
        slots.retain(|weak| weak.upgrade().is_some());
        live
    }

    /// Apply a `show_hidden` change from any caller. When hidden names leave,
    /// the model drops them from every tab's selection first, so no view ever
    /// keeps an invisible item selected against Delete, Cut or Move; the log
    /// carries the count. Then every live grid re-decides its filter in place,
    /// and the open Settings switches sync last.
    fn apply_show_hidden(self: &Rc<Self>, show: bool) {
        if !show {
            let (dropped, events) = {
                let mut workspace = self.workspace.borrow_mut();
                workspace.selection_drop_hidden(|name| is_hidden_name(Path::new(name)))
            };
            crate::log!(
                "hidden",
                "hiding hidden files deselected {dropped} invisible item(s)"
            );
            if !events.is_empty() {
                self.apply_events(&events);
                for event in &events {
                    if let Event::SelectionChanged { window } = event {
                        self.sync_preview_user(*window);
                    }
                }
                self.schedule_save();
            }
        }
        for view in self.live_folder_views() {
            view.set_show_hidden(show);
        }
        let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
        for ui in windows {
            ui.header().refresh_show_hidden_switch(show);
        }
    }

    pub fn set_agent_enabled(self: &Rc<Self>, enabled: bool) -> Outcome {
        crate::agent::set_enabled(self, enabled)
    }

    pub fn clear_command_job(&self) {
        self.command_job.set(None);
    }

    pub fn take_command_job(&self) -> Option<u64> {
        self.command_job.take()
    }

    pub(crate) fn set_reserved_job(&self, token: Option<String>) {
        *self.reserved_job.borrow_mut() = token;
    }

    pub(crate) fn take_reserved_job(&self) -> Option<String> {
        self.reserved_job.borrow_mut().take()
    }

    pub(crate) fn set_pending_authorization(&self, auth: Option<crate::agent::JobAuthorization>) {
        *self.pending_authorization.borrow_mut() = auth;
    }

    pub(crate) fn take_pending_authorization(&self) -> Option<crate::agent::JobAuthorization> {
        self.pending_authorization.borrow_mut().take()
    }

    pub(crate) fn next_work_id(&self) -> u64 {
        let id = self.next_work_id.get().wrapping_add(1);
        self.next_work_id.set(id);
        id
    }

    pub(crate) fn store_pending_run(&self, pending: crate::agent::PendingRun) {
        self.pending_runs
            .borrow_mut()
            .insert(pending.work_id, pending);
    }

    pub(crate) fn take_pending_run(&self, work_id: u64) -> Option<crate::agent::PendingRun> {
        self.pending_runs.borrow_mut().remove(&work_id)
    }

    pub(crate) fn clear_agent_pending(&self) {
        self.pending_runs.borrow_mut().clear();
        self.pending_authorization.borrow_mut().take();
        self.pending_nav.borrow_mut().take();
        self.reserved_job.borrow_mut().take();
    }

    pub(crate) fn set_pending_nav_target(&self, target: Option<(PathBuf, Option<OsString>)>) {
        *self.pending_nav.borrow_mut() = target.map(|(folder, select)| PendingNav {
            expected: None,
            caller: None,
            folder,
            select,
        });
    }

    /// Bind the exact native target to the text the registry is about to
    /// validate. Only trusted UI code calls this, immediately around the one
    /// `nav.go` dispatch.
    fn set_pending_nav_evidence(
        &self,
        text: String,
        folder: PathBuf,
        select: Option<OsString>,
        caller: Caller,
    ) {
        *self.pending_nav.borrow_mut() = Some(PendingNav {
            expected: Some(text),
            caller: Some(caller),
            folder,
            select,
        });
    }

    fn take_pending_nav(&self) -> Option<PendingNav> {
        self.pending_nav.borrow_mut().take()
    }

    #[cfg(test)]
    pub(crate) fn set_pending_nav_evidence_for_tests(
        &self,
        text: String,
        folder: PathBuf,
        select: Option<OsString>,
        caller: Caller,
    ) {
        self.set_pending_nav_evidence(text, folder, select, caller);
    }

    #[cfg(test)]
    pub(crate) fn native_nav_evidence_uses_for_tests(&self) -> usize {
        self.native_nav_evidence_uses.get()
    }

    #[cfg(test)]
    pub(crate) fn set_dirty_preview_for_tests(&self, window: WindowId, path: PathBuf, name: &str) {
        self.dirty_preview_overrides
            .borrow_mut()
            .push((window, path, name.to_string()));
    }

    pub(crate) fn clipboard_reader(&self) -> Rc<dyn crate::fileops::clipboard::Reader> {
        self.clipboard_reader.clone()
    }

    pub(crate) fn volumes(&self) -> Rc<crate::volumes::Volumes> {
        self.volumes.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn install_volumes_for_tests(self: &Rc<Self>, volumes: Rc<crate::volumes::Volumes>) {
        {
            let mut slot = self.volumes.borrow_mut();
            *slot = volumes.clone();
        }
        *self.known_mount_roots.borrow_mut() = mounted_roots(&volumes);
        self.install_volume_wiring();
    }

    /// Every model window, cloned for a read-only agent projection.
    pub fn windows_snapshot(&self) -> Vec<fm_core::workspace::Window> {
        self.workspace.borrow().windows.clone()
    }

    pub fn fileops(&self) -> Option<Rc<FileOps>> {
        self.fileops.borrow().clone()
    }

    /// Freeze the full typed Trash identities selected in the item menu. This
    /// happens before the registry dispatch and before any asynchronous
    /// planning starts.
    pub fn stage_trash_delete(&self, items: Vec<TrashIdentity>) {
        crate::log!(
            "fileops",
            "staged {} selected Trash identity(ies) for permanent deletion",
            items.len()
        );
        *self.pending_trash_delete.borrow_mut() = Some(items);
    }

    /// Take the click-time snapshot exactly once and require its deduplicated
    /// URIs to equal the registry's validated `items` set. A later browser
    /// selection or monitor refresh therefore cannot change the deletion set.
    fn take_trash_delete_for(
        &self,
        command: &CheckedCommand,
    ) -> Result<Vec<TrashIdentity>, String> {
        let Some(Value::TrashItems(requested)) = command.get("items") else {
            return Err("the selected Trash items are missing".to_string());
        };
        let snapshot = self
            .pending_trash_delete
            .borrow_mut()
            .take()
            .unwrap_or_default();
        let mut unique: Vec<TrashIdentity> = Vec::new();
        for identity in snapshot {
            if let Some(existing) = unique
                .iter()
                .find(|candidate| candidate.uri() == identity.uri())
            {
                if existing != &identity {
                    return Err("the selected Trash items are inconsistent".to_string());
                }
                continue;
            }
            unique.push(identity);
        }
        let requested: HashSet<&str> = requested.iter().map(TrashUri::as_str).collect();
        let snapshot: HashSet<&str> = unique.iter().map(|item| item.uri().as_str()).collect();
        if requested != snapshot || unique.is_empty() {
            return Err("the Trash selection changed before deletion".to_string());
        }
        Ok(unique)
    }

    fn restore_session(self: &Rc<Self>) {
        let home = self.home();
        let (workspace, problems) = match &self.session_path {
            Some(path) => session::load(path, &home, session_location_exists),
            None => {
                crate::log!("session", "no session path (HOME and XDG_STATE_HOME unset)");
                (Workspace::with_home(home), Vec::new())
            }
        };
        for problem in &problems {
            crate::log!("session", "{problem}");
        }
        if problems.iter().any(|problem| {
            matches!(
                problem,
                SessionProblem::Parse { .. } | SessionProblem::UnsupportedVersion { .. }
            )
        }) {
            self.preserve_bad.set(true);
        }
        let empty = workspace.windows.is_empty();
        // A missing session file means this is a fresh start; its automatic
        // home tab may be reused by the first command-line open.
        let fresh = self
            .session_path
            .as_ref()
            .is_none_or(|path| !path.is_file());
        self.fresh_home.set(fresh);
        *self.workspace.borrow_mut() = workspace;
        crate::log!(
            "session",
            "restored {} window(s)",
            self.workspace.borrow().windows.len()
        );

        if empty {
            self.open_request(&[]);
        } else {
            let ids: Vec<WindowId> = self
                .workspace
                .borrow()
                .windows
                .iter()
                .map(|window| window.id)
                .collect();
            for id in ids {
                self.build_window(id);
            }
            if let Some(focused) = self.workspace.borrow().focused_window
                && let Some(ui) = self.window(focused)
            {
                ui.present();
            }
        }
        // Persist the restored (and repaired) state once, so a bad file's
        // copy is made even when no one interacts.
        self.schedule_save();
    }

    pub fn home(&self) -> PathBuf {
        self.config.borrow().config().home.clone()
    }

    /// The shared Recent Directories list, copied out before any GTK work.
    pub fn recent_dirs(&self) -> Vec<PathBuf> {
        self.workspace.borrow().recent_dirs.clone()
    }

    pub fn scale(&self) -> f64 {
        let config = self.config.borrow();
        config.config().look.base * config.config().look.scale
    }

    /// The split view's pane gap in design px (`[view] split_gap`, P2bp).
    pub fn split_gap(&self) -> u32 {
        self.config.borrow().config().view.split_gap
    }

    pub fn opacity(&self) -> f64 {
        self.config.borrow().config().look.opacity
    }

    /// The app-wide `[look] title_bar`, read by each new window and by the
    /// file chooser. A change applies to windows built after it.
    pub fn title_bar_mode(&self) -> TitleBarMode {
        self.config.borrow().config().look.title_bar
    }

    pub fn hotkeys(&self) -> BTreeMap<String, fm_core::config::Hotkey> {
        self.config.borrow().config().hotkeys.clone()
    }

    /// False when config.toml did not parse, so a change must never be
    /// written. The shortcut dialog says so instead of pretending to save.
    pub fn config_writable(&self) -> bool {
        self.config.borrow().is_writable()
    }

    pub fn window(&self, id: WindowId) -> Option<Rc<WindowUi>> {
        self.windows.borrow().get(&id).cloned()
    }

    pub fn window_snapshot(&self, id: WindowId) -> Option<fm_core::workspace::Window> {
        self.workspace
            .borrow()
            .windows
            .iter()
            .find(|window| window.id == id)
            .cloned()
    }

    /// Whether an in-progress pointer gesture still belongs to its tab and
    /// folder. This reads the model in place instead of cloning the window on
    /// every motion event; a single folder page also follows the focused tab.
    pub(crate) fn drag_source_valid(
        &self,
        id: WindowId,
        tab: TabId,
        folder: &Path,
        follows_focus: bool,
    ) -> bool {
        let workspace = self.workspace.borrow();
        let Some(window) = workspace.windows.iter().find(|window| window.id == id) else {
            return false;
        };
        if follows_focus && window.focused_tab != tab {
            return false;
        }
        window
            .tab(tab)
            .is_some_and(|candidate| candidate.folder == folder)
    }

    pub fn forget_window(&self, id: WindowId) {
        self.volumes().cancel_window(id);
        self.search.close(id);
        self.windows.borrow_mut().remove(&id);
    }

    fn build_window(self: &Rc<Self>, id: WindowId) {
        self.build_window_sized(id, None);
    }

    fn build_window_sized(self: &Rc<Self>, id: WindowId, size: Option<(i32, i32)>) {
        if self.windows.borrow().contains_key(&id) {
            return;
        }
        if self.headless {
            return;
        }
        let Some(application) = &self.application else {
            return;
        };
        // A picker window is built by the portal module instead of WindowUi:
        // it has no header, tabs, preview or Trash page. Its options were
        // parked before the model window was created.
        if let Some(options) = crate::portal::picker::take_pending(id) {
            crate::portal::picker::build(self, application, id, options);
            crate::log!("window", "opened picker window {id}");
            return;
        }
        let ui = match size {
            Some(size) => WindowUi::new_sized(self, application, id, Some(size)),
            None => WindowUi::new(self, application, id),
        };
        self.windows.borrow_mut().insert(id, ui.clone());
        ui.present();
        if let Some(notice) = crate::log::take_crash_notice() {
            ui.show_summary(&notice, None);
        }
        crate::log!("window", "opened model window {id}");
    }

    /// Rebuild every open model window from the same workspace model. The
    /// model keeps tabs, groups, folders, selections and scroll anchors; the
    /// captured sizes keep each window's frame. Picker windows are not model
    /// windows here and are left alone.
    pub fn reopen_windows(self: &Rc<Self>) {
        let (ids, focused) = {
            let workspace = self.workspace.borrow();
            let ids: Vec<WindowId> = workspace
                .windows
                .iter()
                .map(|window| window.id)
                .filter(|id| self.windows.borrow().contains_key(id))
                .collect();
            (ids, workspace.focused_window)
        };
        let sizes: BTreeMap<WindowId, (i32, i32)> = ids
            .iter()
            .filter_map(|id| {
                let ui = self.windows.borrow().get(id)?.clone();
                let size = (ui.window().width(), ui.window().height());
                (size.0 > 0 && size.1 > 0).then_some((*id, size))
            })
            .collect();
        for id in &ids {
            if let Some(ui) = self.windows.borrow_mut().remove(id) {
                ui.window().destroy();
            }
        }
        // Destroying a window closes its search (`forget_window`); stop the
        // poll as `destroy_window` does when none is left.
        self.stop_search_poll_if_idle();
        for id in &ids {
            self.build_window_sized(*id, sizes.get(id).copied());
        }
        if let Some(focused) = focused
            && let Some(ui) = self.window(focused)
        {
            ui.present();
        }
        crate::log!(
            "window",
            "reopened {} window(s) for the title-bar setting",
            ids.len()
        );
    }

    fn destroy_window(&self, id: WindowId) {
        // A pending mount belongs to the window that started it. Cancel
        // through its own cancellable before the parent window is destroyed.
        self.volumes().cancel_window(id);
        self.search.close(id);
        self.stop_search_poll_if_idle();
        if crate::portal::picker::forget(id) {
            crate::log!("window", "closed picker window {id}");
            return;
        }
        if let Some(ui) = self.windows.borrow_mut().remove(&id) {
            ui.window().destroy();
            crate::log!("window", "closed model window {id}");
        }
    }

    /// A GTK window became active: its model window is now the focused one.
    pub fn activate_window(self: &Rc<Self>, id: WindowId) {
        let result = self.workspace.borrow_mut().focus_window(id);
        self.finish(result);
    }

    /// Focus the window before a header click or hotkey runs in it.
    fn focus_model_window(self: &Rc<Self>, id: WindowId) {
        let result = self.workspace.borrow_mut().focus_window(id);
        if let Ok(events) = result
            && !events.is_empty()
        {
            self.apply_events(&events);
        }
    }

    /// This process is the file-chooser picker. Both view constructors read it so
    /// a picker's sidebar and grid are read-only without new parameters.
    pub fn is_portal(&self) -> bool {
        self.portal
    }

    /// Open one picker window at `folder`. The options are parked for
    /// `build_window`, which builds the portal view instead of a `WindowUi`.
    pub(crate) fn open_picker_window(
        self: &Rc<Self>,
        folder: PathBuf,
        options: crate::portal::picker::PickerOptions,
    ) -> Option<WindowId> {
        let events = self.workspace.borrow_mut().window_new(Some(folder)).ok()?;
        let id = events.iter().find_map(|event| match event {
            Event::WindowOpened(id) => Some(*id),
            _ => None,
        })?;
        crate::portal::picker::set_pending(id, options);
        self.apply_events(&events);
        Some(id)
    }

    /// Close one picker's model window. `window.close` acts on the focused
    /// window, so this focuses first; the resulting `WindowClosed` event
    /// destroys the picker's own GTK window.
    pub(crate) fn close_picker_window(self: &Rc<Self>, id: WindowId) {
        self.focus_model_window(id);
        let result = self.workspace.borrow_mut().window_close();
        self.finish(result);
    }

    /// Whether the exact window/tab pair still exists and belongs together.
    /// Used by the socket bridge after asynchronous evidence returns.
    pub(crate) fn execution_target_valid(&self, target: crate::agent::ExecutionTarget) -> bool {
        self.window_snapshot(target.window)
            .and_then(|window| window.tab(target.tab).map(|_| ()))
            .is_some()
    }

    /// Bind a validated socket target immediately before its effect. This is
    /// intentionally not the UI's pre-validation focus wrapper: callers run
    /// registry validation first, and a refused command never reaches here.
    /// It also does not leave the Trash page; `handle_command` still decides
    /// that per command.
    pub(crate) fn bind_execution_target(
        self: &Rc<Self>,
        target: crate::agent::ExecutionTarget,
    ) -> bool {
        let focused_window = self.workspace.borrow_mut().focus_window(target.window);
        match focused_window {
            Ok(events) => {
                if !events.is_empty() {
                    self.apply_events(&events);
                }
            }
            Err(_) => return false,
        }
        let focused_tab = self.workspace.borrow_mut().focus_tab(target.tab);
        match focused_tab {
            Ok(events) => {
                if !events.is_empty() {
                    self.apply_events(&events);
                }
                true
            }
            Err(_) => false,
        }
    }

    /// A tab, group or sidebar destination was chosen. That is explicit
    /// navigation, unlike a job or monitor refresh, so Trash steps aside.
    fn leave_trash_for_navigation(self: &Rc<Self>, window: WindowId) {
        if let Some(ui) = self.window(window) {
            ui.leave_trash();
        }
    }

    /// The one command path. Validation happens in `Registry`; the handler
    /// knows which window and caller ran it.
    pub fn dispatch_for_window(
        self: &Rc<Self>,
        window: WindowId,
        caller: Caller,
        invocation: Invocation,
    ) {
        let ui = self.window(window);
        let messages = ui.as_ref().map(|ui| ui.messages_shown());
        let outcome = self.dispatch_with_outcome(window, caller, &invocation);
        log_outcome(&invocation, &outcome);
        // A menu entry or a key that did nothing says why, unless the handler
        // already did.
        if matches!(caller, Caller::Ui | Caller::Hotkey)
            && let Some(ui) = ui
            && Some(ui.messages_shown()) == messages
            && let Some(why) = refusal_words(&outcome)
        {
            ui.show_summary(&why, None);
        }
    }

    /// The same production path as [`Self::dispatch_for_window`], returning
    /// the registry's outcome for a caller that must react to acceptance.
    pub(crate) fn dispatch_with_outcome(
        self: &Rc<Self>,
        window: WindowId,
        caller: Caller,
        invocation: &Invocation,
    ) -> Outcome {
        self.focus_model_window(window);
        let mut handler = commands::UiHandler {
            caller,
            window,
            process: Rc::downgrade(self),
        };
        Registry::new().dispatch(caller, invocation, &mut handler)
    }

    /// Focus a pill and then run a command against it. The pill-click events
    /// are applied together with the command's, so the header is rebuilt once
    /// and the button that started this is not removed mid-signal.
    pub fn focus_pill_and_dispatch(
        self: &Rc<Self>,
        window: WindowId,
        index: usize,
        invocation: Invocation,
    ) {
        self.focus_model_window(window);
        let click = self.workspace.borrow_mut().pill_click(index);
        let mut handler = commands::UiHandler {
            caller: Caller::Ui,
            window,
            process: Rc::downgrade(self),
        };
        let outcome = Registry::new().dispatch(Caller::Ui, &invocation, &mut handler);
        if let Outcome::Error(error) = outcome {
            crate::log!("command", "{error}");
            if let Ok(events) = click {
                self.apply_events(&events);
            }
        }
    }

    pub fn pill_click(
        self: &Rc<Self>,
        window: WindowId,
        index: usize,
        modifiers: gtk::gdk::ModifierType,
    ) {
        self.leave_trash_for_navigation(window);
        self.focus_model_window(window);
        let result = {
            let mut workspace = self.workspace.borrow_mut();
            if modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                workspace.pill_ctrl_click(index)
            } else if modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                workspace.pill_shift_click(index)
            } else {
                workspace.pill_click(index)
            }
        };
        self.finish(result);
    }

    pub fn focus_pill(self: &Rc<Self>, window: WindowId, index: usize) {
        self.leave_trash_for_navigation(window);
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().pill_click(index);
        self.finish(result);
    }

    /// Focus one split tile's tab, used by every click that lands in a tile.
    pub fn focus_tab(self: &Rc<Self>, window: WindowId, tab: TabId) {
        self.leave_trash_for_navigation(window);
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().focus_tab(tab);
        self.finish(result);
    }

    /// Focus a tile and then run a command against that tab (a tile's ✕, or
    /// its Open in New Window).
    pub fn focus_tab_and_dispatch(
        self: &Rc<Self>,
        window: WindowId,
        tab: TabId,
        invocation: Invocation,
    ) {
        self.leave_trash_for_navigation(window);
        self.focus_model_window(window);
        let focus = self.workspace.borrow_mut().focus_tab(tab);
        let mut handler = commands::UiHandler {
            caller: Caller::Ui,
            window,
            process: Rc::downgrade(self),
        };
        let outcome = Registry::new().dispatch(Caller::Ui, &invocation, &mut handler);
        if let Outcome::Error(error) = outcome {
            crate::log!("command", "{error}");
            if let Ok(events) = focus {
                self.apply_events(&events);
            }
        }
    }

    pub fn clear_pill_selection(self: &Rc<Self>, window: WindowId) {
        let index = self
            .window_snapshot(window)
            .and_then(|window| window.focused_pill_index());
        if let Some(index) = index {
            self.focus_pill(window, index);
        }
    }

    pub fn open_request(self: &Rc<Self>, paths: &[PathBuf]) {
        crate::log!("launch", "open request: {paths:?}");
        if !paths.is_empty()
            && let Some(window) = self.focused_window_id()
        {
            self.leave_trash_for_navigation(window);
        }
        let result = self.workspace.borrow_mut().open_request(paths);
        self.finish(result);
    }

    pub fn clear_fresh_home(&self) {
        self.fresh_home.set(false);
    }

    pub(crate) fn focused_window_id(&self) -> Option<WindowId> {
        self.workspace.borrow().focused_window
    }

    /// Command-line arguments: a folder is a tab; files in one folder share a
    /// tab with all of them selected (P2l item 5).
    pub fn open_arguments(self: &Rc<Self>, paths: &[PathBuf], reuse_fresh: bool) {
        let groups = crate::cli::group_arguments(paths, &|path| path.is_dir());
        if groups.is_empty() {
            return;
        }
        let mut reuse = reuse_fresh && self.fresh_home.replace(false);
        for group in groups {
            let Some(window) = self.focused_window_id() else {
                return;
            };
            match group {
                crate::cli::Argument::Folder(folder) => {
                    crate::log!("launch", "argument folder {}", folder.display());
                    if reuse {
                        self.nav_go_path(window, folder);
                    } else {
                        self.open_request(&[folder]);
                    }
                }
                crate::cli::Argument::Files { folder, names } => {
                    crate::log!(
                        "launch",
                        "argument files in {}: {:?}",
                        folder.display(),
                        names
                    );
                    if reuse {
                        self.nav_go_select(window, folder.clone(), &names);
                    } else {
                        self.open_request(std::slice::from_ref(&folder));
                    }
                    let Some(window) = self.focused_window_id() else {
                        return;
                    };
                    self.selection_all(window, &names);
                    crate::log!(
                        "launch",
                        "command line selected {} file(s) in {}: {:?}",
                        names.len(),
                        folder.display(),
                        names
                    );
                }
            }
            reuse = false;
        }
        if let Some(window) = self.focused_window_id() {
            let tabs = self
                .window_snapshot(window)
                .map(|window| window.tab_count())
                .unwrap_or(0);
            let selected = self
                .window_snapshot(window)
                .and_then(|window| {
                    window
                        .tab(window.focused_tab)
                        .map(|tab| tab.selection.names.len())
                })
                .unwrap_or(0);
            crate::log!(
                "launch",
                "command line done: {tabs} tab(s), {selected} selected in the focused tab"
            );
        }
    }

    /// A FileManager1 call uses the same grouping as launch arguments, then
    /// hands its xdg-activation token to the window it presented. GTK's
    /// `gtk_window_set_startup_id` forwards that token to
    /// `xdg_activation_v1_activate` on Wayland and must run before `present`
    /// (`gtk-4.22.4:gtk/gtkwindow.c:5446`; `gdk/wayland/gdktoplevel-wayland.c:1219`).
    pub fn open_arguments_with_startup(
        self: &Rc<Self>,
        paths: &[PathBuf],
        reuse_fresh: bool,
        startup_id: Option<&str>,
    ) {
        // A bus-started FileManager1 process hands a ShowItemProperties call to
        // this running instance with a reserved hint instead of a tab request.
        if startup_id == Some(crate::filemanager1::PROPERTIES_HINT) {
            self.open_properties(paths);
            return;
        }
        self.open_arguments(paths, reuse_fresh);
        let Some(window) = self.focused_window_id() else {
            return;
        };
        let Some(ui) = self.window(window) else {
            return;
        };
        if let Some(startup_id) = startup_id
            && !startup_id.is_empty()
        {
            ui.window().set_startup_id(startup_id);
        }
        ui.present();
    }

    /// Show Properties for a `ShowItemProperties` call. The primary instance
    /// restores its session first, so there is always a window to be
    /// transient for; a fresh process with no session gets a home window.
    pub fn open_properties(self: &Rc<Self>, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        if self.focused_window_id().is_none() {
            self.open_request(&[]);
        }
        let Some(window) = self.focused_window_id() else {
            return;
        };
        self.leave_trash_for_navigation(window);
        self.focus_model_window(window);
        if let Some(ui) = self.window(window) {
            ui.present();
            properties::show(&ui, paths, fm_core::admin::Scope::User);
        }
    }

    pub fn tab_folder(&self, window: WindowId, tab: TabId) -> Option<PathBuf> {
        self.window_snapshot(window)
            .and_then(|window| window.tab(tab).map(|tab| tab.folder.clone()))
    }

    /// 700 ms over a header pill focuses its tab without rebuilding the header
    /// (which would remove the pill under the drag).
    pub fn spring_focus_pill(self: &Rc<Self>, window: WindowId, index: usize) {
        self.leave_trash_for_navigation(window);
        self.suppress_header.set(true);
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().pill_click(index);
        self.finish(result);
        self.suppress_header.set(false);
        if let Some(ui) = self.window(window) {
            ui.update_content();
        }
        crate::log!("dnd", "spring-loaded header pill {index}");
    }

    /// The same for a split tile's pill.
    pub fn spring_focus_tab(self: &Rc<Self>, window: WindowId, tab: TabId) {
        self.leave_trash_for_navigation(window);
        self.suppress_header.set(true);
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().focus_tab(tab);
        self.finish(result);
        self.suppress_header.set(false);
        if let Some(ui) = self.window(window) {
            ui.update_content();
        }
        crate::log!("dnd", "spring-loaded tile {tab}");
    }

    /// A drag ended: the header can follow the spring-loaded focus again.
    pub fn drag_finished(self: &Rc<Self>, window: WindowId) {
        if let Some(ui) = self.window(window) {
            ui.refresh_header(false);
            ui.update_content();
        }
    }

    pub fn show_drop_reason(&self, window: WindowId, reason: &str) {
        crate::log!("dnd", "refused: {reason}");
        if let Some(ui) = self.window(window) {
            ui.show_summary(&format!("Cannot drop: {reason}"), None);
        }
    }

    /// Submit a folder drop with the action frozen at the drop callback. The
    /// negotiation, not a later filesystem query, chose Copy or Move; the
    /// worker owns the conflict dialog, progress, Cancel and undo.
    pub fn drop_on_folder(
        self: &Rc<Self>,
        window: WindowId,
        target: PathBuf,
        paths: Vec<PathBuf>,
        intent: DropIntent,
    ) {
        // A picker never accepts a drop: that would copy or move files.
        if crate::portal::picker::is_live(window) {
            self.show_drop_reason(window, "dropping is off in the file chooser");
            return;
        }
        if paths.is_empty() {
            return;
        }
        if fm_core::archive::split_path(&target).is_some() {
            crate::log!("archive", "refused a drop into {}", target.display());
            self.show_drop_reason(window, crate::folder::archive::READ_ONLY);
            return;
        }
        if let Err(reason) = dnd::validate_folder_drop(&target, &paths) {
            self.show_drop_reason(window, &reason);
            return;
        }
        // Dropping into an administrator tab is off. Spring-loading a pill can
        // make the admin tab focused mid-drag, and a split tile can show one
        // unfocused, so check both rather than trust the grid's own state.
        let into_admin = self.focused_admin(window)
            || self.window_snapshot(window).is_some_and(|window| {
                window.groups.values().any(|group| {
                    group
                        .tabs
                        .iter()
                        .any(|tab| tab.admin && tab.folder == target)
                })
            });
        if into_admin {
            crate::log!("admin", "refused a drop into an administrator tab");
            self.show_drop_reason(window, "dropping is off in an administrator tab");
            return;
        }
        let count = paths.len();
        let action = intent.action();
        // Archive rows are a private type and always a copy: the archive is
        // read-only, so a MOVE request can never move its source.
        match fm_core::fileops::classify_copy_sources(&paths) {
            Ok(fm_core::fileops::CopySources::Archive { archive, entries }) => {
                if let Some(fileops) = self.fileops() {
                    let request = Request::Extract {
                        archive,
                        entries,
                        to: target.clone(),
                        wrap: None,
                        scope: fm_core::admin::Scope::User,
                    };
                    let settle = fileops.clone();
                    let settle_request = request.clone();
                    let settle_target = target.clone();
                    let run = Rc::new(move || {
                        let id = settle.submit(window, settle_request.clone(), false, None);
                        crate::log!(
                            "dnd",
                            "drop {count} archive entr(y/ies) into {} -> extract job {id}",
                            settle_target.display()
                        );
                    });
                    if !self.gate_archive_password(window, &request, run) {
                        let id = fileops.submit(window, request, false, None);
                        crate::log!(
                            "dnd",
                            "drop {count} archive entr(y/ies) into {} -> extract job {id}",
                            target.display()
                        );
                    }
                }
                return;
            }
            Ok(fm_core::fileops::CopySources::Files(_)) => {}
            Err(reason) => {
                self.show_drop_reason(window, &reason);
                return;
            }
        }
        let operation =
            dnd::operation_for_action(&dnd::Target::Grid(target.clone()), &paths, action);
        let (request, chosen) = match operation {
            Ok(dnd::Operation::Copy { to }) => (
                Request::Copy {
                    paths,
                    to,
                    scope: fm_core::admin::Scope::User,
                    target_scope: fm_core::admin::Scope::User,
                    helper: false,
                },
                dnd::DropAction::Copy,
            ),
            Ok(dnd::Operation::Move { to }) => (
                Request::Move {
                    paths,
                    to,
                    scope: fm_core::admin::Scope::User,
                    target_scope: fm_core::admin::Scope::User,
                },
                dnd::DropAction::Move,
            ),
            Ok(_) => return,
            Err(reason) => {
                self.show_drop_reason(window, &reason);
                return;
            }
        };
        if let Some(fileops) = self.fileops() {
            let id = fileops.submit(window, request, false, None);
            crate::log!(
                "dnd",
                "drop {count} item(s) into {}: source {}, selected {}, target preference {}, filesystem {}, modifiers {}, final {} -> job {id}",
                target.display(),
                intent.source_text(),
                dnd::action_text(intent.selected()),
                dnd::action_text(intent.requested()),
                dnd::filesystem_text(intent.filesystem()),
                intent.modifiers_text(),
                dnd::action_text(Some(chosen))
            );
        }
    }

    /// The Trash button: `file.trash` for every dropped path, modifiers
    /// ignored.
    pub fn drop_on_trash(self: &Rc<Self>, window: WindowId, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if paths.iter().any(|path| {
            fm_core::archive::split_path(path)
                .is_some_and(|(_, inner)| !inner.as_os_str().is_empty())
        }) {
            self.show_drop_reason(window, crate::folder::archive::READ_ONLY);
            return;
        }
        let count = paths.len();
        if let Some(fileops) = self.fileops() {
            let id = fileops.submit(
                window,
                Request::Trash {
                    paths,
                    scope: fm_core::admin::Scope::User,
                },
                false,
                None,
            );
            crate::log!("dnd", "drop {count} item(s) on the Trash -> job {id}");
        }
    }

    /// Pin dropped folders, one `pins.add` per folder. Files are filtered by
    /// the caller before this point.
    pub fn pin_folders(self: &Rc<Self>, window: WindowId, folders: Vec<PathBuf>) {
        // Pinning writes config.toml; the picker is read-only there.
        if crate::portal::picker::is_live(window) {
            self.show_drop_reason(window, "pinning is off in the file chooser");
            return;
        }
        for folder in folders {
            crate::log!("dnd", "pin {}", folder.display());
            self.dispatch_for_window(
                window,
                Caller::Ui,
                Invocation::with_paths("pins.add", vec![path_arg("path", &folder)]),
            );
        }
    }

    /// A grid click in one split tile: focus that tab first, then select, and
    /// apply both operations' events as one update.
    pub fn file_click_tab(
        self: &Rc<Self>,
        window: WindowId,
        tab: Option<TabId>,
        request: ClickRequest,
    ) {
        self.focus_model_window(window);
        let mut events = Vec::new();
        {
            let mut workspace = self.workspace.borrow_mut();
            if let Some(tab) = tab {
                match workspace.focus_tab(tab) {
                    Ok(mut focus) => events.append(&mut focus),
                    Err(error) => {
                        crate::log!("workspace", "{error}");
                        return;
                    }
                }
            }
            let result = match request {
                ClickRequest::Plain(name) => workspace.file_click(name),
                ClickRequest::Ctrl(name) => workspace.file_ctrl_click(name),
                ClickRequest::Shift { name, order } => workspace.file_shift_click(name, &order),
            };
            match result {
                Ok(mut result) => events.append(&mut result),
                Err(error) => crate::log!("workspace", "{error}"),
            }
        }
        if events.is_empty() {
            return;
        }
        self.apply_events(&events);
        // A pointer or keyboard selection is explicit user intent, even when
        // it re-selects the item already selected after Save As. Apply it
        // after the model refresh so a saved preview override is released.
        self.sync_preview_user(window);
        self.schedule_save();
    }

    /// Apply one rubber-band result to its originating tile. Focus that tab
    /// first, so a drag in a non-focused split tile updates that tile and not
    /// its sibling; both model events are delivered as one refresh. This is
    /// the pointer equivalent of `file_click_tab`, including the user preview
    /// update and the debounced session save.
    pub fn selection_drag_tab(
        self: &Rc<Self>,
        window: WindowId,
        tab: TabId,
        hits: &[OsString],
        ctrl: bool,
        shift: bool,
    ) {
        self.focus_model_window(window);
        let mut events = Vec::new();
        {
            let mut workspace = self.workspace.borrow_mut();
            match workspace.focus_tab(tab) {
                Ok(mut focus) => events.append(&mut focus),
                Err(error) => {
                    crate::log!("workspace", "{error}");
                    return;
                }
            }
            match workspace.selection_drag(hits, ctrl, shift) {
                Ok(mut selection) => events.append(&mut selection),
                Err(error) => crate::log!("workspace", "{error}"),
            }
        }
        if events.is_empty() {
            return;
        }
        self.apply_events(&events);
        self.sync_preview_user(window);
        self.schedule_save();
    }

    fn sync_preview_user(&self, window: WindowId) {
        let Some(ui) = self.window(window) else {
            return;
        };
        let selection = self
            .window_snapshot(window)
            .and_then(|window| {
                window
                    .tab(window.focused_tab)
                    .map(|tab| Selection::from_names(&tab.folder, &tab.selection.names))
            })
            .unwrap_or(Selection::None);
        ui.preview().set_selection_user(selection);
    }

    pub fn selection_all(self: &Rc<Self>, window: WindowId, names: &[OsString]) {
        if let Some(ui) = self.window(window)
            && ui.trash_active()
        {
            ui.trash_select_all();
            return;
        }
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().selection_all(names);
        self.finish(result);
        self.sync_preview_user(window);
    }

    pub fn selection_none(self: &Rc<Self>, window: WindowId) {
        if let Some(ui) = self.window(window)
            && ui.trash_active()
        {
            ui.trash_select_none();
            return;
        }
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().selection_none();
        self.finish(result);
        self.sync_preview_user(window);
    }

    /// A tile drop, after the UI has hit-tested it. The model decides whether
    /// the move is refused.
    pub fn apply_tile_drop(
        self: &Rc<Self>,
        window: WindowId,
        from: TabId,
        drop: fm_core::workspace::Drop,
    ) {
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().apply_tile_drop(from, drop);
        self.finish(result);
    }

    /// Every column's width, written once when a column-border drag ends or
    /// a double-click resets them (P2bp).
    pub fn set_column_widths(
        self: &Rc<Self>,
        window: WindowId,
        widths: Vec<fm_core::workspace::Width>,
    ) {
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().set_column_widths(widths);
        self.finish(result);
    }

    /// One column's hand heights, written once when its border drag ends.
    pub fn set_column_heights(self: &Rc<Self>, window: WindowId, column: usize, heights: Heights) {
        self.focus_model_window(window);
        let result = self
            .workspace
            .borrow_mut()
            .set_column_heights(column, heights);
        self.finish(result);
    }

    /// Record one tile's anchor. `fm-core` records the focused tab only, so an
    /// unfocused tile is focused for the one update and the old focus is put
    /// back without touching the UI.
    pub fn record_scroll_anchor_for(
        self: &Rc<Self>,
        window: WindowId,
        tab: Option<TabId>,
        name: OsString,
    ) {
        self.focus_model_window(window);
        let mut events = Vec::new();
        let mut hidden = false;
        {
            let mut workspace = self.workspace.borrow_mut();
            let previous = workspace.focused().map(|window| window.focused_tab);
            if let Some(tab) = tab
                && previous != Some(tab)
            {
                match workspace.focus_tab(tab) {
                    Ok(_) => hidden = true,
                    Err(error) => crate::log!("workspace", "{error}"),
                }
            }
            match workspace.record_scroll_anchor(Some(name)) {
                Ok(mut result) => {
                    if !hidden {
                        events.append(&mut result);
                    }
                }
                Err(error) => crate::log!("workspace", "{error}"),
            }
            if hidden && let Some(previous) = previous {
                let _ = workspace.focus_tab(previous);
            }
        }
        if !events.is_empty() {
            self.apply_events(&events);
        }
        self.schedule_save();
    }

    /// Navigate the focused tab to `path` without going through a string
    /// command, so a non-UTF-8 folder name survives.
    pub fn nav_go_path(self: &Rc<Self>, window: WindowId, path: PathBuf) {
        self.leave_trash_for_navigation(window);
        self.focus_model_window(window);
        let result = self.workspace.borrow_mut().nav_go(path, None);
        self.finish(result);
    }

    pub fn open_recent_folder(self: &Rc<Self>, window: WindowId, path: PathBuf) {
        if path.is_dir() {
            self.nav_go_path(window, path);
        } else if let Some(ui) = self.window(window) {
            ui.show_summary(&format!("Folder unavailable: {}", path.display()), None);
        }
    }

    /// The command line's file form: `nav_go(folder, select)` picks the first
    /// name, then `selection_all` adds the rest of the group.
    fn nav_go_select(self: &Rc<Self>, window: WindowId, path: PathBuf, names: &[OsString]) {
        self.leave_trash_for_navigation(window);
        self.focus_model_window(window);
        let result = self
            .workspace
            .borrow_mut()
            .nav_go(path, names.first().cloned());
        self.finish(result);
        self.sync_preview_user(window);
    }

    /// Open a grid item: a folder navigates, a file launches. The decision is
    /// pure; the only filesystem calls are `is_dir`/`is_file`, which follow a
    /// symlink to its target. A UTF-8 path goes through the named commands;
    /// a non-UTF-8 one uses the model and launch code directly.
    pub fn open_path(self: &Rc<Self>, window: WindowId, path: PathBuf) {
        // In a picker, a double-click or Enter accepts a file and enters a
        // folder; nothing is ever launched.
        if crate::portal::picker::get(window).is_some() {
            crate::portal::picker::open_path(self, window, path);
            return;
        }
        // P2bq: only a plain archive (or an archive with no known type) is
        // entered; a `.docx` and other zip-based documents launch their app.
        if !self.focused_admin(window) && fm_core::archive::opens_as_folder(&path) {
            self.nav_go_path(window, path);
            return;
        }
        match decision(path.is_dir(), path.is_file()) {
            OpenDecision::Navigate => {
                self.dispatch_for_window(
                    window,
                    Caller::Ui,
                    Invocation::with_paths("nav.go", vec![path_arg("path", &path)]),
                );
            }
            OpenDecision::Launch => {
                self.dispatch_for_window(
                    window,
                    Caller::Ui,
                    Invocation::with_paths("file.open", vec![path_arg("paths", &path)]),
                );
            }
            OpenDecision::Missing => {
                crate::log!("open", "{} is gone; nothing to open", path.display())
            }
        }
    }

    /// Whether the window's focused tab is an administrator tab.
    pub fn focused_admin(&self, window: WindowId) -> bool {
        self.window_snapshot(window)
            .and_then(|window| {
                let tab = window.focused_tab;
                window.tab(tab).map(|tab| tab.admin)
            })
            .unwrap_or(false)
    }

    pub(crate) fn archive_cache(&self) -> Rc<crate::folder::archive::Cache> {
        self.archive_cache.clone()
    }

    /// The password the window unlocked for `archive`, while its size and
    /// mtime still match.
    pub(crate) fn archive_password(&self, archive: &Path) -> Option<fm_core::archive::Password> {
        self.archive_passwords.get(archive)
    }

    pub(crate) fn archive_passwords(&self) -> Arc<fm_core::archive::PasswordStore> {
        self.archive_passwords.clone()
    }

    pub(crate) fn archive_unlocked(&self, archive: &Path) -> bool {
        self.archive_password(archive).is_some()
    }

    /// Keep an unlocked password for this process and the file-op worker.
    pub(crate) fn remember_archive_password(
        &self,
        archive: &Path,
        password: fm_core::archive::Password,
    ) {
        self.archive_passwords.insert(archive, password);
    }

    /// Forget a password that did not work, so the next attempt asks again.
    pub(crate) fn forget_archive_password(&self, archive: &Path) {
        self.archive_passwords.remove(archive);
    }

    /// Whether a selection touches an encrypted entry this window has not
    /// unlocked. Uses the index the tab already read, so the question comes
    /// before the job.
    pub(crate) fn archive_selection_locked(
        &self,
        archive: &Path,
        index: &fm_core::archive::ArchiveIndex,
        entries: &[std::ffi::OsString],
    ) -> bool {
        crate::folder::archive::locked_selection(self.archive_unlocked(archive), index, entries)
    }

    /// Ask for an archive password before a job that the index says touches an
    /// encrypted entry. Returns `true` when the request was parked on the
    /// dialog; `run` submits it after the unlock.
    pub(crate) fn gate_archive_password(
        self: &Rc<Self>,
        window: WindowId,
        request: &Request,
        run: Rc<dyn Fn()>,
    ) -> bool {
        let (archive, entries) = match request {
            Request::Extract {
                archive, entries, ..
            }
            | Request::ExportArchiveEntries {
                archive, entries, ..
            } => (archive.clone(), entries.clone()),
            Request::OpenArchiveEntry { archive, entry, .. } => {
                (archive.clone(), vec![entry.clone()])
            }
            _ => return false,
        };
        let Some(index) = self.archive_cache.latest(&archive) else {
            return false;
        };
        if !self.archive_selection_locked(&archive, &index, &entries) {
            return false;
        }
        let process = self.clone();
        let request_done = request.clone();
        let archive_done = archive.clone();
        self.prompt_archive_password(
            window,
            &archive,
            false,
            Rc::new(move |password| match password {
                Some(password) => {
                    process.remember_archive_password(&archive_done, password);
                    run();
                }
                None => {
                    let message = match request_done {
                        Request::OpenArchiveEntry { .. } => "Opening cancelled.",
                        _ => "Extraction cancelled.",
                    };
                    process.fileop_refused(window, 0, &request_done, message);
                }
            }),
        );
        true
    }

    /// Ask for `archive`'s password in a small dialog. `done` gets `None` when
    /// the user cancels; a password is stored by the caller through
    /// [`Process::remember_archive_password`].
    pub(crate) fn prompt_archive_password(
        self: &Rc<Self>,
        window: WindowId,
        archive: &Path,
        wrong: bool,
        done: Rc<dyn Fn(Option<fm_core::archive::Password>)>,
    ) {
        let Some(ui) = self.window(window) else {
            done(None);
            return;
        };
        crate::fileops::dialogs::prompt_password(&ui, archive, wrong, done);
    }

    /// The archive the focused tab is inside, if any. A tab at an archive's
    /// root (`~/Downloads/a.zip`) counts.
    pub(crate) fn focused_archive(&self, window: WindowId) -> Option<PathBuf> {
        let folder = self.current_folder(window)?;
        if folder.is_dir() {
            return None;
        }
        fm_core::archive::split_path(&folder).map(|(archive, _)| archive)
    }

    /// The archive entry a through-path names, from the process cache. The
    /// selection's `FileInfo` and the index share the same inner name, so A3
    /// receives A1's `Entry` rather than a stat on a path that cannot exist.
    pub(crate) fn archive_entry_at(&self, path: &Path) -> Option<fm_core::archive::Entry> {
        let (archive, inner) = fm_core::archive::split_path(path)?;
        if inner.as_os_str().is_empty() {
            return None;
        }
        let index = self.archive_cache.latest(&archive)?;
        index.entry(&inner).cloned()
    }

    pub(crate) fn archive_folder_at(&self, path: &Path) -> bool {
        self.archive_entry_at(path)
            .is_some_and(|entry| entry.is_folder())
    }

    /// Mount GVfs's administrator location once per process. The polkit prompt
    /// belongs to the mount; `done` runs on the main thread afterwards. P2z's
    /// administrator tab and P2ab's administrator save share this path.
    pub(crate) fn ensure_admin_mount<F>(self: &Rc<Self>, window: WindowId, path: &Path, done: F)
    where
        F: FnOnce(Result<(), String>) + 'static,
    {
        if self.admin_mounted.get() {
            done(Ok(()));
            return;
        }
        let Some(ui) = self.window(window) else {
            done(Err("the window is gone".to_string()));
            return;
        };
        let Some(uri) = fm_core::admin::scoped_uri(path, fm_core::admin::Scope::Admin) else {
            done(Err(
                "The administrator path could not be encoded.".to_string()
            ));
            return;
        };
        let parent: gtk::Window = ui.window().clone().upcast();
        let operation = gtk::MountOperation::new(Some(&parent));
        let keep = operation.clone();
        let cancellable = gio::Cancellable::new();
        let weak = Rc::downgrade(self);
        let mount_path = path.to_path_buf();
        gio::File::for_uri(&uri).mount_enclosing_volume(
            gio::MountMountFlags::NONE,
            Some(&operation),
            Some(&cancellable),
            move |result| {
                drop(keep);
                let Some(process) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(()) => {
                        process.admin_mounted.set(true);
                        crate::log!(
                            "admin",
                            "mount granted for {} (kept until logout; Gimbal never unmounts it)",
                            mount_path.display()
                        );
                        done(Ok(()));
                    }
                    Err(error) => {
                        let cancelled = error.matches(gio::IOErrorEnum::Cancelled)
                            || error.message().to_lowercase().contains("cancel");
                        let message = if cancelled {
                            "Administrator access was not granted.".to_string()
                        } else {
                            format!("Administrator access was not granted: {error}")
                        };
                        crate::log!(
                            "admin",
                            "mount failed for {}: {}",
                            mount_path.display(),
                            if cancelled {
                                "cancelled"
                            } else {
                                error.message()
                            }
                        );
                        done(Err(message));
                    }
                }
            },
        );
    }

    /// Open a checked folder as an administrator tab. The first request in a
    /// session mounts GVfs's admin backend, which is where polkit asks for the
    /// password. A cancelled or failed mount opens no tab.
    fn open_admin_tab(self: &Rc<Self>, window: WindowId, folder: PathBuf) -> Outcome {
        let current_uid = match fm_core::admin::current_uid() {
            Ok(uid) => uid,
            Err(error) => return Outcome::Failed(error),
        };
        if let Err(problem) = fm_core::admin::check_admin_folder(&folder, current_uid) {
            let message = problem.message().to_string();
            if let Some(ui) = self.window(window) {
                ui.show_summary(&message, None);
            }
            return Outcome::Failed(message);
        }
        if self.admin_mounted.get() {
            return self.finish_admin_open(window, &folder);
        }
        let weak = Rc::downgrade(self);
        let folder = folder.clone();
        let mount_folder = folder.clone();
        self.ensure_admin_mount(window, &mount_folder, move |result| {
            let Some(process) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(()) => {
                    process.finish_admin_open(window, &folder);
                }
                Err(message) => {
                    if let Some(ui) = process.window(window) {
                        ui.show_summary(&message, None);
                    }
                }
            }
        });
        Outcome::Done
    }

    fn finish_admin_open(self: &Rc<Self>, _window: WindowId, folder: &Path) -> Outcome {
        let result = self
            .workspace
            .borrow_mut()
            .tab_new_admin(folder.to_path_buf());
        if result.is_ok() {
            crate::log!("admin", "opened administrator tab at {}", folder.display());
        }
        self.finish(result)
    }

    /// Open one file inside an archive through the fileops worker: it writes a
    /// read-only copy into Gimbal's cache, then the window launches it.
    fn open_archive_entry(
        self: &Rc<Self>,
        window: WindowId,
        path: &Path,
        app: Option<String>,
        chooser: bool,
    ) -> Result<(), String> {
        let Some((archive, inner)) = fm_core::archive::split_path(path) else {
            return Err("this file is not inside an archive".to_string());
        };
        if inner.as_os_str().is_empty() {
            return Err("this path is the archive itself".to_string());
        }
        let Some(fileops) = self.fileops() else {
            return Err("the file-operation worker is unavailable".to_string());
        };
        let scope = if self.focused_admin(window) {
            fm_core::admin::Scope::Admin
        } else {
            fm_core::admin::Scope::User
        };
        let request = Request::OpenArchiveEntry {
            archive,
            entry: inner.into_os_string(),
            app,
            chooser,
            scope,
        };
        let settle = fileops.clone();
        let settle_request = request.clone();
        let run = Rc::new(move || {
            settle.submit(window, settle_request.clone(), false, None);
        });
        if !self.gate_archive_password(window, &request, run) {
            fileops.submit(window, request, false, None);
        }
        Ok(())
    }

    /// The one launch path, shared by `file.open` and a double-click. The
    /// command bridge reports the real error; a double-click only logs it.
    pub fn launch_file(&self, path: &Path) -> Result<(), String> {
        let file = gio::File::for_path(path);
        let uri = file.uri().to_string();
        // GIO types every empty file application/x-zerosize, whatever its
        // name, and launch_default_for_uri finds no handler for that type. An
        // empty file still opens: its app is the default for its name's type.
        let queried = file
            .query_info(
                "standard::content-type",
                gio::FileQueryInfoFlags::NONE,
                None::<&gio::Cancellable>,
            )
            .ok()
            .and_then(|info| info.content_type())
            .map(|content_type| content_type.to_string());
        let launched = match queried.as_deref() {
            Some(fm_core::admin::EMPTY_FILE_TYPE) => {
                let by_name = gio::content_type_guess(Some(path), None).0.to_string();
                match gio::AppInfo::default_for_type(&by_name, false) {
                    Some(app) => app.launch_uris(&[uri.as_str()], None::<&gio::AppLaunchContext>),
                    None => Err(glib::Error::new(
                        gio::IOErrorEnum::NotSupported,
                        &format!("no application is registered for {by_name}"),
                    )),
                }
            }
            _ => gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>),
        };
        match launched {
            Ok(()) => {
                crate::log!("open", "launched {}", path.display());
                Ok(())
            }
            Err(error) => {
                crate::log!("open", "could not launch {}: {error}", path.display());
                Err(format!("could not launch {}: {error}", path.display()))
            }
        }
    }

    /// Open one file the user does not own through the default application's
    /// administrator backend. No root process starts: GVfs or KIO shows the
    /// desktop's polkit prompt and does the I/O as root.
    /// P2bs: `file.delete-as-admin`, `file.take-ownership` and
    /// `file.copy-as-admin`, from the blocked-job dialog only. The guard
    /// rails are checked first; since P2bt the job runs through the
    /// administrator helper, which asks for the password once.
    fn admin_file_command(
        self: &Rc<Self>,
        window: WindowId,
        caller: Caller,
        command: &CheckedCommand,
    ) -> Outcome {
        use fm_core::admin::Scope;
        let name = command.name();
        if caller != Caller::Ui {
            return Outcome::Failed(format!("{name} is available only from the window"));
        }
        let Some(paths) = argument_paths(command, "paths").filter(|paths| !paths.is_empty()) else {
            return Outcome::Failed(format!("{name} needs paths"));
        };
        if name != "file.copy-as-admin"
            && let Some(refusal) = fm_core::fileops::access::admin_refusals(&paths)
        {
            if let Some(ui) = self.window(window) {
                ui.show_summary(&refusal, None);
            }
            return Outcome::Failed(refusal);
        }
        let destination = argument_path(command, "to");
        let (request, then) = match name {
            "file.delete-as-admin" => (
                Request::DeletePermanent {
                    paths,
                    scope: Scope::Admin,
                    helper: true,
                },
                None,
            ),
            "file.copy-as-admin" => {
                let Some(to) = destination else {
                    return Outcome::Failed("file.copy-as-admin needs a destination".to_string());
                };
                (
                    Request::Copy {
                        paths,
                        to,
                        scope: Scope::Admin,
                        target_scope: Scope::User,
                        helper: true,
                    },
                    None,
                )
            }
            _ => {
                let then = match (argument_text(command, "then").as_deref(), destination) {
                    (Some("trash"), _) => Some(Request::Trash {
                        paths: paths.clone(),
                        scope: Scope::User,
                    }),
                    (Some("move"), Some(to)) => Some(Request::Move {
                        paths: paths.clone(),
                        to,
                        scope: Scope::User,
                        target_scope: Scope::User,
                    }),
                    (None | Some("none"), _) => None,
                    (Some(other), _) => {
                        return Outcome::Failed(format!(
                            "file.take-ownership can't continue with \u{201c}{other}\u{201d}"
                        ));
                    }
                };
                (
                    Request::TakeOwnership {
                        paths,
                        scope: Scope::Admin,
                    },
                    then,
                )
            }
        };
        crate::log!("admin", "{name}: {}", request.summary());
        // P2bt: all three run through the administrator helper, which asks
        // for the password once, through pkexec, when the job reaches its
        // first administrator step. No `admin://` mount (a second prompt).
        if let Some(fileops) = self.fileops() {
            match then {
                Some(then) => {
                    fileops.submit_then(window, request, then);
                }
                None => {
                    fileops.submit(window, request, false, None);
                }
            }
        }
        Outcome::Done
    }

    fn launch_file_as_admin(self: &Rc<Self>, window: WindowId, path: &Path) -> Result<(), String> {
        let content_type = gio::File::for_path(path)
            .query_info(
                "standard::content-type",
                gio::FileQueryInfoFlags::NONE,
                None::<&gio::Cancellable>,
            )
            .ok()
            .and_then(|info| info.content_type())
            .map(|content_type| content_type.to_string())
            .unwrap_or_else(|| gio::content_type_guess(Some(path), None).0.to_string());
        // GIO types every empty file application/x-zerosize, whatever its
        // name, and nothing handles that type. An empty root-owned config file
        // is a common thing to open as administrator, so use the name instead.
        let by_name = gio::content_type_guess(Some(path), None).0.to_string();
        let content_type = fm_core::admin::lookup_type(&content_type, &by_name).to_string();

        let Some(app) = gio::AppInfo::default_for_type(&content_type, false) else {
            return Err(format!(
                "No default application opens {}.",
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
            ));
        };

        let fields = desktop_entry_fields(&app);
        let family = fm_core::admin::app_family(
            fields.categories.as_deref(),
            fields.exec.as_deref(),
            fields.flatpak,
            fields.snap,
        );
        let app_name = app.name().to_string();
        let app_id = app
            .id()
            .map_or_else(|| app_name.clone(), |id| id.to_string());

        let kio_missing = family == fm_core::admin::AppFamily::Kio && !kio_admin_installed();
        let uri = if kio_missing {
            None
        } else {
            fm_core::admin::admin_uri(family, path)
        };

        let Some(uri) = uri else {
            let message = match family {
                fm_core::admin::AppFamily::PathOnly => format!(
                    "{app_name} can't open administrator files. Open it with a GNOME or KDE editor."
                ),
                fm_core::admin::AppFamily::Sandboxed => {
                    format!("{app_name} runs in a sandbox and can't open administrator files.")
                }
                fm_core::admin::AppFamily::Kio => format!(
                    "{app_name} needs kio-admin to open administrator files (sudo apt install kio-admin)."
                ),
                fm_core::admin::AppFamily::Gio => {
                    format!("{app_name} cannot open an administrator file.")
                }
            };
            if let Some(ui) = self.window(window) {
                ui.show_summary(&message, None);
            }
            crate::log!(
                "admin",
                "no launch for {app_id} ({}): {}",
                family.as_str(),
                if kio_missing {
                    "kio-admin is not installed"
                } else {
                    "no administrator URL"
                }
            );
            return Ok(());
        };

        let scheme = uri.split(':').next().unwrap_or("admin");
        crate::log!(
            "admin",
            "launched {app_id} ({}) via {scheme}",
            family.as_str()
        );
        let context = self
            .window(window)
            .map(|ui| gtk::prelude::RootExt::display(ui.window()).app_launch_context());
        app.launch_uris(&[uri.as_str()], context.as_ref())
            .map_err(|error| format!("could not launch {app_name}: {error}"))?;
        Ok(())
    }

    /// `group.open` validates every folder before the pure model operation,
    /// so a missing path leaves the workspace untouched. The one `group:` log
    /// line reports the count and the new pill, or why it was refused.
    fn group_open_command(self: &Rc<Self>, paths: Vec<PathBuf>) -> Outcome {
        if let Some(missing) = paths.iter().find(|path| !path.is_dir()) {
            crate::log!(
                "group",
                "refused {} folders: {} is not an existing folder",
                paths.len(),
                missing.display()
            );
            return Outcome::Failed(format!("{} is not an existing folder", missing.display()));
        }

        let count = paths.len();
        let result = self.workspace.borrow_mut().group_open(paths);
        match &result {
            Ok(events) => {
                let pill = events.iter().find_map(|event| match event {
                    Event::TabAdded { index, .. } => Some(*index),
                    _ => None,
                });
                match pill {
                    Some(pill) => crate::log!(
                        "group",
                        "opened {count} folders as one group at pill {pill}"
                    ),
                    None => crate::log!("group", "opened {count} folders as one group"),
                }
            }
            Err(error) => crate::log!("group", "refused {count} folders: {error}"),
        }
        self.finish(result)
    }

    /// The anchor the item menu used. The Open With submenu opens from the
    /// same grid cell after the item menu has closed.
    fn take_openwith_anchor(&self) -> Option<gtk::Widget> {
        self.openwith_anchor.borrow_mut().take()
    }

    pub fn selected_paths(&self, window: WindowId) -> Vec<PathBuf> {
        let Some(window) = self.window_snapshot(window) else {
            return Vec::new();
        };
        let Some(tab) = window.tab(window.focused_tab) else {
            return Vec::new();
        };
        tab.selection
            .names
            .iter()
            .map(|name| tab.folder.join(name))
            .collect()
    }

    // -----------------------------------------------------------------------
    // Search routing
    // -----------------------------------------------------------------------

    /// Whatever shows this window's search results: a main window's `WindowUi`
    /// or the file chooser's `Picker`. It is the only place that knows both
    /// exist, so the routing below never branches on which one it has.
    pub(crate) fn search_surface(
        &self,
        window: WindowId,
    ) -> Option<Rc<dyn crate::search::SearchSurface>> {
        if let Some(ui) = self.window(window) {
            return Some(ui);
        }
        crate::portal::picker::get(window)
            .map(|picker| picker as Rc<dyn crate::search::SearchSurface>)
    }

    /// Whether this command is one the results page's archive menu issued for
    /// paths inside the focused archive. The read-only results page refuses
    /// file actions in general so a hotkey can never touch the hidden folder
    /// selection; an explicit path from a result is the one exception.
    fn names_archive_results(&self, window: WindowId, command: &CheckedCommand) -> bool {
        if !matches!(
            command.name(),
            "file.open"
                | "file.open-with"
                | "file.copy-to-clipboard"
                | "file.extract"
                | "file.properties"
        ) {
            return false;
        }
        let Some(paths) = argument_paths(command, "paths").filter(|paths| !paths.is_empty()) else {
            return false;
        };
        let Some(archive) = self.focused_archive(window) else {
            return false;
        };
        paths.iter().all(|path| {
            fm_core::archive::split_path(path)
                .is_some_and(|(found, inner)| found == archive && !inner.as_os_str().is_empty())
        })
    }

    /// The exact tab and folder a new search captures. Split tiles share one
    /// focused tab, so this is only ever the focused tile's folder.
    fn search_target(&self, window: WindowId) -> Option<(TabId, PathBuf)> {
        let window = self.window_snapshot(window)?;
        let tab = window.tab(window.focused_tab)?;
        Some((tab.id, tab.folder.clone()))
    }

    /// The archive context for a search root, when the root is a through-path.
    /// The index comes from the cache the archive tab already filled; a miss
    /// is listed by the search worker rather than here.
    fn archive_search_for(&self, root: &Path) -> Option<crate::search::ArchiveSearch> {
        let (archive, _inner) = fm_core::archive::split_path(root)?;
        // The exact key, never the preview's key-agnostic lookup: an index
        // whose file has changed is stale, and the worker should list it again.
        let index = crate::folder::archive::CacheKey::for_path(&archive)
            .and_then(|key| self.archive_cache.get(&key));
        let password = self.archive_password(&archive);
        Some(
            crate::search::ArchiveSearch::new(archive)
                .with_index(index)
                .with_password(password),
        )
    }

    fn ensure_search_poll(self: &Rc<Self>) {
        if self.headless || self.search_poll.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(
            std::time::Duration::from_millis(crate::search::SEARCH_POLL_MS),
            move || {
                let Some(process) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                process.search_in_poll.set(true);
                let active = process.poll_search_all();
                process.search_in_poll.set(false);
                if active && process.search.needs_poll() {
                    glib::ControlFlow::Continue
                } else {
                    process.search_poll.borrow_mut().take();
                    glib::ControlFlow::Break
                }
            },
        );
        *self.search_poll.borrow_mut() = Some(source);
    }

    fn stop_search_poll_if_idle(&self) {
        if self.search_in_poll.get() {
            return;
        }
        if self.search.session_count() == 0
            && let Some(source) = self.search_poll.borrow_mut().take()
        {
            source.remove();
        }
    }

    fn poll_search_all(self: &Rc<Self>) -> bool {
        for window in self.search.sessions() {
            self.poll_search_window(window);
        }
        self.search.session_count() > 0
    }

    fn poll_search_window(self: &Rc<Self>, window: WindowId) {
        let tick = self.search.poll(window);
        if let Some(reason) = tick.revoked {
            // The completed or partial root disappeared. Revoke the session
            // (pending activation, batches and monitors are already dropped),
            // restore ordinary content and explain the removal.
            crate::log!(
                "search",
                "root lifetime revoked the page: {}",
                reason.label()
            );
            self.close_search(window);
            if let Some(surface) = self.search_surface(window) {
                if tick.archive_changed {
                    surface.search_message("Search closed — the archive changed on disk.");
                } else {
                    surface.search_message(&format!("Search unavailable — {}.", reason.label()));
                }
            }
            return;
        }
        if let Some(need) = tick.archive_password {
            self.prompt_search_archive_password(window, need);
            return;
        }
        let missing_root = tick.terminal
            && self.search.view(window).is_some_and(|view| {
                matches!(
                    view.phase,
                    crate::search::SearchPhase::Unavailable(fm_core::search::RootFailure::Missing)
                )
            });
        if missing_root {
            // The root disappeared: no late batch may revive the page.
            self.close_search(window);
            if let Some(surface) = self.search_surface(window) {
                surface.search_message("Search unavailable — the folder no longer exists.");
            }
            return;
        }
        if let Some(surface) = self.search_surface(window) {
            if !tick.alive {
                surface.search_revoked();
            } else {
                // A failed root clears the retained rows; do not repaint a
                // batch from earlier in the same tick under an unavailable page.
                let unavailable = tick.terminal
                    && self.search.view(window).is_some_and(|view| {
                        matches!(view.phase, crate::search::SearchPhase::Unavailable(_))
                    });
                if !unavailable && !tick.changes.is_empty() {
                    surface.search_changes(&tick.changes);
                }
                if tick.changed
                    && let Some(view) = self.search.view(window)
                {
                    surface.search_status(&view);
                }
            }
        }
        if let Some(ready) = tick.activation {
            self.finish_search_activation(window, ready);
        }
    }

    /// Cancel and remove a window's session, then restore ordinary content.
    /// This is a transient view lifecycle operation, not a new command.
    pub fn close_search(self: &Rc<Self>, window: WindowId) {
        let closed = self.search.close(window);
        if let Some(surface) = self.search_surface(window) {
            surface.search_revoked();
        }
        if closed {
            self.stop_search_poll_if_idle();
        }
    }

    /// Clearing the entry cancels the session but leaves the entry open for a
    /// new query. No new command is involved.
    pub fn cancel_search(self: &Rc<Self>, window: WindowId) {
        let closed = self.search.close(window);
        if let Some(surface) = self.search_surface(window) {
            surface.search_cleared();
        }
        if closed {
            self.stop_search_poll_if_idle();
        }
    }

    /// A deferred archive listing needed a password. Ask with P2bi's prompt and
    /// submit the same query again on Unlock; Cancel closes the search, which is
    /// the page's normal way out.
    fn prompt_search_archive_password(
        self: &Rc<Self>,
        window: WindowId,
        need: crate::search::ArchivePasswordRequest,
    ) {
        let archive = need.archive.clone();
        let wrong = matches!(
            need.problem,
            fm_core::archive::PasswordProblem::Wrong { .. }
        );
        if wrong {
            self.forget_archive_password(&archive);
        }
        let process = self.clone();
        let archive_done = archive.clone();
        self.prompt_archive_password(
            window,
            &archive,
            wrong,
            Rc::new(move |password| match password {
                Some(password) => {
                    process.remember_archive_password(&archive_done, password.clone());
                    match process.search.resume_with_password(window, password) {
                        Some(Ok(view)) => {
                            if let Some(surface) = process.search_surface(window) {
                                surface.begin_search(&view);
                            }
                            process.ensure_search_poll();
                        }
                        Some(Err(message)) => {
                            if let Some(surface) = process.search_surface(window) {
                                surface.search_message(&message);
                            }
                            crate::log!("search", "{message}");
                        }
                        None => process.close_search(window),
                    }
                }
                None => {
                    process.close_search(window);
                    if let Some(surface) = process.search_surface(window) {
                        surface.search_message("Search cancelled.");
                    }
                }
            }),
        );
    }

    fn restart_search(self: &Rc<Self>, window: WindowId) {
        let Some(result) = self.search.restart(window) else {
            self.close_search(window);
            return;
        };
        match result {
            Ok(view) => {
                if let Some(surface) = self.search_surface(window) {
                    surface.begin_search(&view);
                }
                self.ensure_search_poll();
            }
            Err(message) => {
                if let Some(surface) = self.search_surface(window) {
                    surface.search_message(&message);
                }
                crate::log!("search", "{message}");
            }
        }
    }

    /// The rules a query is filtered by have changed under it — the dialog picked
    /// another file-type filter, or pressed Ctrl+H — so the query on screen is
    /// submitted again with the rules it should now have. `SearchRuntime::restart`
    /// repeats the filter the session was submitted with, which is exactly what
    /// just changed; this asks the surface again. A window with no query showing
    /// does nothing, and the poll is armed for the new generation either way.
    pub(crate) fn requery_search(self: &Rc<Self>, window: WindowId) {
        let Some(surface) = self.search_surface(window) else {
            return;
        };
        if self.search.view(window).is_none() {
            return;
        }
        let filter = surface.search_filter();
        match self.search.resubmit(window, filter) {
            Some(Ok(view)) => {
                crate::log!(
                    "search",
                    "generation {} re-asked with the surface's own rules",
                    view.generation
                );
                surface.begin_search(&view);
                self.ensure_search_poll();
            }
            Some(Err(message)) => {
                crate::log!("search", "{message}");
                surface.search_message(&message);
            }
            None => self.close_search(window),
        }
    }

    /// A selected result asks the existing preview for its exact path. It does
    /// not touch the model's hidden folder selection and never enables editing.
    /// A surface with no preview panel — the file chooser — just updates its
    /// notice line.
    pub(crate) fn search_preview(self: &Rc<Self>, window: WindowId, generation: u64, index: usize) {
        let Some(selection) = self.search_selection(window, generation, index) else {
            return;
        };
        self.search.clear_notice(window);
        if let Some(surface) = self.search_surface(window) {
            if let Some(view) = self.search.view(window) {
                surface.search_status(&view);
            }
            surface.preview_result(&selection);
        }
    }

    fn search_selection(
        &self,
        window: WindowId,
        generation: u64,
        index: usize,
    ) -> Option<Selection> {
        let hit = self.search.result(window, generation, index)?;
        Some(Selection::file(hit.path))
    }

    /// Enter or double-click: start a bounded worker lookup for the captured
    /// window/tab/root/generation and exact native path. No GTK-thread metadata
    /// lookup occurs, and no navigation starts until the worker returns.
    pub(crate) fn search_activate(
        self: &Rc<Self>,
        window: WindowId,
        generation: u64,
        index: usize,
    ) {
        let Some(hit) = self.search.result(window, generation, index) else {
            return;
        };
        let Some(snapshot) = self.window_snapshot(window) else {
            self.close_search(window);
            return;
        };
        // An archive result does not exist on disk, so it is routed before
        // the worker probe. The model/session is revalidated first: a stale
        // row can never open or navigate elsewhere.
        if hit.archived {
            if !self
                .search
                .activation_valid(window, generation, &hit.path, &snapshot)
            {
                self.close_search(window);
                if let Some(surface) = self.search_surface(window) {
                    surface.search_revoked();
                }
                return;
            }
            match crate::search::result_route(hit.archived, hit.kind) {
                crate::search::ResultRoute::Navigate => {
                    self.nav_go_path(window, hit.path);
                }
                crate::search::ResultRoute::OpenArchiveEntry => {
                    match self.open_archive_entry(window, &hit.path, None, false) {
                        Ok(()) => self.close_search(window),
                        Err(error) => {
                            let text = format!("Search result unavailable: {error}");
                            self.search.notice(window, &text);
                            if let Some(surface) = self.search_surface(window)
                                && let Some(view) = self.search.view(window)
                            {
                                surface.search_status(&view);
                            }
                        }
                    }
                }
                crate::search::ResultRoute::Probe => {}
            }
            return;
        }
        match self
            .search
            .begin_activation(window, generation, hit.path, &snapshot)
        {
            crate::search::ActivationStart::Started => {
                self.ensure_search_poll();
            }
            crate::search::ActivationStart::AlreadyPending => {}
            crate::search::ActivationStart::Busy(message) => {
                crate::log!("search", "{message}");
                self.search.notice(window, &message);
                if let Some(surface) = self.search_surface(window)
                    && let Some(view) = self.search.view(window)
                {
                    surface.search_status(&view);
                }
            }
            crate::search::ActivationStart::Revoked => {
                if let Some(surface) = self.search_surface(window) {
                    surface.search_revoked();
                }
                self.stop_search_poll_if_idle();
            }
        }
    }

    /// A right press on an archive result. The menu is A2's archive row menu;
    /// every action carries the result's own path, so the hidden folder
    /// selection is never consulted.
    pub(crate) fn search_result_menu(
        self: &Rc<Self>,
        window: WindowId,
        path: PathBuf,
        is_folder: bool,
        anchor: &gtk::Widget,
        at: (f64, f64),
    ) {
        let Some(ui) = self.window(window) else {
            return;
        };
        *self.openwith_anchor.borrow_mut() = Some(anchor.clone());
        let menu = crate::search::result_menu(is_folder, &path);
        dialogs::show_menu(&ui, "search result menu", anchor, &menu, Some(at));
    }

    /// A worker finished the activation lookup. Revalidate the complete model
    /// target and session, then dispatch the existing `nav.go` through the real
    /// registry. The exact native target travels as one-shot typed evidence
    /// bound to the validated text and `Caller::Ui`.
    fn finish_search_activation(
        self: &Rc<Self>,
        window: WindowId,
        ready: crate::search::ActivationReady,
    ) {
        let path = ready.path.clone();
        let Some(snapshot) = self.window_snapshot(window) else {
            self.close_search(window);
            return;
        };
        if !self
            .search
            .activation_valid(window, ready.generation, &ready.path, &snapshot)
        {
            self.close_search(window);
            if let Some(surface) = self.search_surface(window) {
                surface.search_revoked();
            }
            return;
        }
        let target = match ready.target {
            Ok(target) => target,
            Err(message) => {
                let text = format!("Search result unavailable: {message}");
                self.search.notice(window, &text);
                if let Some(surface) = self.search_surface(window)
                    && let Some(view) = self.search.view(window)
                {
                    surface.search_status(&view);
                }
                return;
            }
        };
        let crate::search::NativeNavTarget { folder, select } = target;
        // The one place the two surfaces' activation differs: `select` is the
        // worker's own answer that this result is a regular file, and a file
        // chooser answers its call with it instead of going to look at it. A
        // folder result, and every result in a main window, navigates.
        if select.is_some()
            && let Some(surface) = self.search_surface(window)
            && let Some(answer) = surface.consume_file_result(&path)
        {
            // Answered: the dialog is closing, and `destroy_window` ends its
            // search. Refused: the results stay up and say why.
            if let Err(message) = answer {
                self.search.notice(window, message);
                if let Some(view) = self.search.view(window) {
                    surface.search_status(&view);
                }
            }
            return;
        }
        let same_folder = snapshot
            .tab(snapshot.focused_tab)
            .is_some_and(|tab| tab.folder == folder);
        let selected_name = select.clone();
        let text = path
            .to_str()
            .map(str::to_string)
            .unwrap_or_else(|| crate::search::NATIVE_NAV_PLACEHOLDER.to_string());
        self.set_pending_nav_evidence(text.clone(), folder.clone(), select, Caller::Ui);
        let outcome = self.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new("nav.go", vec![("path".to_string(), text)]),
        );
        // The handler consumes the evidence only after registry acceptance. A
        // refusal must leave no latent target for a later command.
        self.take_pending_nav();
        match outcome {
            Outcome::Done => {
                // The model's same-folder nav.go is a no-op; select the exact
                // file by name after the accepted navigation. A symlink that
                // resolves to a directory navigates elsewhere, so it is not
                // selected here.
                let landed = self.window_snapshot(window).and_then(|window| {
                    window.tab(window.focused_tab).map(|tab| tab.folder.clone())
                });
                if same_folder
                    && let Some(name) = selected_name
                    && landed.as_deref() == Some(folder.as_path())
                {
                    self.file_click_tab(
                        window,
                        Some(snapshot.focused_tab),
                        ClickRequest::Plain(name),
                    );
                }
                self.close_search(window);
            }
            Outcome::Failed(message) => {
                let text = format!("{message}: {}", path.display());
                self.search.notice(window, &text);
                if let Some(surface) = self.search_surface(window)
                    && let Some(view) = self.search.view(window)
                {
                    surface.search_status(&view);
                }
            }
            Outcome::Error(error) => {
                let text = format!("Could not open {}: {error}", path.display());
                self.search.notice(window, &text);
                if let Some(surface) = self.search_surface(window)
                    && let Some(view) = self.search.view(window)
                {
                    surface.search_status(&view);
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn search_selection_for_tests(
        &self,
        window: WindowId,
        generation: u64,
        index: usize,
    ) -> Option<Selection> {
        self.search_selection(window, generation, index)
    }

    #[cfg(test)]
    pub(crate) fn poll_search_for_tests(self: &Rc<Self>) {
        self.poll_search_all();
    }

    #[cfg(test)]
    pub(crate) fn search_view_for_tests(&self, window: WindowId) -> Option<SearchView> {
        self.search.view(window)
    }

    #[cfg(test)]
    pub(crate) fn search_root_event_for_tests(&self, window: WindowId) {
        self.search.root_changed(window);
    }

    #[cfg(test)]
    pub(crate) fn search_monitor_count_for_tests(&self) -> usize {
        self.search.monitor_count_for_tests()
    }

    #[cfg(test)]
    pub(crate) fn search_result_paths_for_tests(&self, window: WindowId) -> Vec<PathBuf> {
        let Some(view) = self.search.view(window) else {
            return Vec::new();
        };
        (0..view.rows)
            .filter_map(|index| self.search.result(window, view.generation, index))
            .map(|hit| hit.path)
            .collect()
    }

    pub fn quit_now(self: &Rc<Self>) {
        // P2bl: a job still running at shutdown is logged; its journal
        // (P2bn) lets the next launch resume it.
        if let Some(busy) = self.fileops().and_then(|fileops| fileops.busy()) {
            crate::log!(
                "fileops",
                "job {} interrupted at shutdown: {}/{} bytes; partial target {}",
                busy.id,
                busy.done,
                busy.total
                    .map(|total| total.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                busy.target
                    .as_deref()
                    .map(|target| target.display().to_string())
                    .unwrap_or_else(|| "none".to_string())
            );
        }
        self.save_now(true);
        // Revoke monitors, pending activations and root checks before the app
        // leaves. A blocked native lookup is never joined.
        self.search.shutdown();
        self.volumes().shutdown();
        // Owned Poppler children must be killed/reaped while their workers
        // still exist; setting a flag after `application.quit` is too late.
        crate::folder::size::shutdown();
        crate::pdf::shutdown();
        crate::log::shutdown();
        if let Some(application) = &self.application {
            application.quit();
        }
    }

    /// Quit rechecks every current model window before the application leaves.
    /// One request is active at a time; Cancel aborts the whole request. A
    /// window that becomes dirty during another window's question, or is
    /// created dirty meanwhile, is still asked before `quit_now`.
    pub fn request_quit(self: &Rc<Self>) {
        // P2bl/P2bn: Quit while a job runs asks first, in the focused window.
        if !self.portal
            && !self.job_close_answered.get()
            && let Some(busy) = self.fileops().and_then(|fileops| fileops.busy())
            && let Some(ui) = self.focused_window_id().and_then(|id| self.window(id))
        {
            let weak = Rc::downgrade(self);
            dialogs::ask_close_during_job(
                &ui,
                &busy,
                Rc::new(move |answer| {
                    let Some(process) = weak.upgrade() else {
                        return;
                    };
                    crate::log!("fileops", "quit during a job: {answer:?}");
                    match answer {
                        dialogs::CloseAnswer::Cancel => {}
                        dialogs::CloseAnswer::KeepRunning => {
                            process.keep_requested.set(true);
                            let ids: Vec<WindowId> =
                                process.windows.borrow().keys().copied().collect();
                            for id in ids {
                                process.close_answered(id);
                            }
                        }
                        dialogs::CloseAnswer::StopAndClose => {
                            let again = Rc::downgrade(&process);
                            process.stop_jobs_then(Box::new(move || {
                                if let Some(process) = again.upgrade() {
                                    process.job_close_answered.set(true);
                                    process.request_quit();
                                    process.job_close_answered.set(false);
                                }
                            }));
                        }
                    }
                }),
            );
            return;
        }
        let request = match self.quit.borrow_mut().begin() {
            Some(request) => request,
            None => {
                crate::log!("quit", "a quit request is already waiting for an answer");
                return;
            }
        };
        self.advance_quit(request);
    }

    fn window_activities(&self) -> Vec<(WindowId, Option<fm_core::preview::EditorActivity>)> {
        self.windows
            .borrow()
            .iter()
            .map(|(id, ui)| (*id, ui.preview().activity()))
            .collect()
    }

    fn advance_quit(self: &Rc<Self>, request: u64) {
        let step = self
            .quit
            .borrow_mut()
            .next(request, &self.window_activities());
        match step {
            QuitStep::Inactive => {
                crate::log!("quit", "a stale quit continuation was ignored");
            }
            QuitStep::Finish => {
                // A callback from a cancelled or superseded request never
                // reaches the final quit.
                if self.quit.borrow().is_active(request) {
                    self.quit.borrow_mut().cancel(request);
                    self.quit_now();
                }
            }
            QuitStep::Prompt { window } => {
                let Some(ui) = self.window(window) else {
                    // The window disappeared while the request was active.
                    self.advance_quit(request);
                    return;
                };
                let process = Rc::downgrade(self);
                let proceed: Rc<dyn Fn()> = Rc::new(move || {
                    if let Some(process) = process.upgrade() {
                        process.advance_quit(request);
                    }
                });
                let process = Rc::downgrade(self);
                let cancel: Rc<dyn Fn()> = Rc::new(move || {
                    if let Some(process) = process.upgrade() {
                        process.cancel_quit(request);
                    }
                });
                match ui.preview().guard_close(proceed, cancel) {
                    CloseGuard::Waiting => {}
                    CloseGuard::Free => {
                        // The preview stopped needing attention between the
                        // check and the dialog. Rescan every window instead of
                        // quitting over a stale answer.
                        self.advance_quit(request);
                    }
                    CloseGuard::Busy => {
                        // An ordinary window-close dialog already owns this
                        // panel. Leave it intact and cancel this Quit attempt;
                        // a later Quit starts fresh once that close resolves.
                        crate::log!(
                            "quit",
                            "window {window} already owns a close dialog; quit cancelled"
                        );
                        self.cancel_quit(request);
                    }
                }
            }
        }
    }

    fn cancel_quit(&self, request: u64) {
        if self.quit.borrow().is_active(request) {
            crate::log!("quit", "the pending quit was cancelled");
            self.quit.borrow_mut().cancel(request);
        }
    }

    fn finish(
        self: &Rc<Self>,
        result: Result<Vec<Event>, fm_core::workspace::WorkspaceError>,
    ) -> Outcome {
        match result {
            Ok(events) => {
                if !events.is_empty() {
                    self.apply_events(&events);
                    self.schedule_save();
                }
                Outcome::Done
            }
            Err(error) => {
                crate::log!("workspace", "{error}");
                let message = error.to_string();
                *self.last_failure.borrow_mut() = Some(message.clone());
                Outcome::Failed(message)
            }
        }
    }

    /// Model events drive the UI: one function per event kind.
    pub fn apply_events(self: &Rc<Self>, events: &[Event]) {
        // Headless tests have no widgets to reborrow the workspace during a
        // refresh. Enforce the same reentrant delivery contract there.
        #[cfg(test)]
        assert!(
            self.workspace.try_borrow_mut().is_ok(),
            "release the workspace borrow before delivering model events"
        );
        for event in events {
            crate::log!("model", "{event:?}");
            self.on_event(event);
        }
    }

    fn on_event(self: &Rc<Self>, event: &Event) {
        match event {
            Event::WindowOpened(id) => self.on_window_opened(*id),
            Event::WindowClosed(id) => self.on_window_closed(*id),
            Event::WindowFocused(id) => self.on_window_focused(*id),
            Event::LastWindowClosed => self.on_last_window_closed(),
            Event::TabAdded { window, .. } => self.on_tab_added(*window),
            Event::TabClosed { window, .. } => self.on_tab_closed(*window),
            Event::TabMoved { window, .. } => self.on_tab_moved(*window),
            Event::GroupFormed { window, .. } => self.on_group_formed(*window),
            Event::GroupDissolved { window, .. } => self.on_group_dissolved(*window),
            Event::GroupRenamed { window, .. } => self.on_group_renamed(*window),
            Event::FocusChanged { window, .. } => self.on_focus_changed(*window),
            Event::PillMoved { window, .. } => self.on_pill_moved(*window),
            Event::LayoutChanged { window, .. } => self.on_layout_changed(*window),
            Event::SelectionChanged { window } => self.on_selection_changed(*window),
            Event::Navigated { window, folder, .. } => self.on_navigated(*window, folder),
            Event::ScrollAnchorChanged { window, .. } => self.on_scroll_anchor_changed(*window),
            Event::TabScopeChanged { window, .. } => {
                self.refresh(*window, false);
                // The folder did not change, so re-read it in the new scope;
                // this also reveals or hides the banner and tile border.
                if let Some(ui) = self.window(*window) {
                    ui.reload_folder();
                }
            }
        }
    }

    fn on_window_opened(self: &Rc<Self>, id: WindowId) {
        self.build_window(id);
    }

    fn on_window_closed(self: &Rc<Self>, id: WindowId) {
        self.destroy_window(id);
    }

    fn on_window_focused(self: &Rc<Self>, id: WindowId) {
        // Do not present here: presenting from inside an is-active notify
        // ping-pongs between two windows. New windows are presented when they
        // are built, and the session's focused window is presented last.
        crate::log!("focus", "model window {id} is now the focused one");
    }

    fn on_last_window_closed(self: &Rc<Self>) {
        // The picker leaves through GApplication's inactivity timeout, not a
        // synchronous quit: closing one dialog while another is open must not
        // end the process, and the 60 s hold is the only thing that may.
        if self.portal {
            crate::log!("portal", "the last picker window closed");
            return;
        }
        // P2bn: Keep Running holds the application until the job is done.
        if self.keep_requested.get()
            && let Some(busy) = self.fileops().and_then(|fileops| fileops.busy())
            && let Some(application) = &self.application
        {
            *self.keep_running.borrow_mut() = Some(application.hold());
            crate::log!(
                "fileops",
                "the last window closed; job {} keeps running in the background",
                busy.id
            );
            return;
        }
        self.keep_requested.set(false);
        self.quit_now();
    }

    /// The close question's answer (P2bl/P2bn).
    fn close_after_job_answer(self: &Rc<Self>, window: WindowId, answer: dialogs::CloseAnswer) {
        crate::log!("fileops", "close during a job: {answer:?}");
        match answer {
            dialogs::CloseAnswer::Cancel => {}
            dialogs::CloseAnswer::KeepRunning => {
                self.keep_requested.set(true);
                self.close_answered(window);
            }
            dialogs::CloseAnswer::StopAndClose => {
                let weak = Rc::downgrade(self);
                self.stop_jobs_then(Box::new(move || {
                    if let Some(process) = weak.upgrade() {
                        process.close_answered(window);
                    }
                }));
            }
        }
    }

    /// Close `window` now that the job question is answered.
    fn close_answered(self: &Rc<Self>, window: WindowId) {
        let Some(ui) = self.window(window) else {
            return;
        };
        self.job_close_answered.set(true);
        ui.dispatch(Caller::Ui, Invocation::new("window.close", Vec::new()));
        self.job_close_answered.set(false);
    }

    /// Cancel every job, then run `then` once the worker has reported the
    /// cancel, or after 5 s (logged).
    fn stop_jobs_then(self: &Rc<Self>, then: Box<dyn FnOnce()>) {
        let Some(fileops) = self.fileops() else {
            then();
            return;
        };
        // The question promised that the job can be resumed next time.
        fm_core::fileops::journal::keep_stopped_jobs();
        fileops.cancel_all();
        let started = std::time::Instant::now();
        let then = Cell::new(Some(then));
        glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            let idle = fileops.busy().is_none();
            let late = started.elapsed() >= std::time::Duration::from_secs(5);
            if !idle && !late {
                return glib::ControlFlow::Continue;
            }
            if late && !idle {
                crate::log!("fileops", "the job didn't stop within 5 s; closing anyway");
            }
            if let Some(then) = then.take() {
                then();
            }
            glib::ControlFlow::Break
        });
    }

    /// P2bn: jobs a stopped Gimbal Files left half-done (it was killed,
    /// crashed, or the computer shut off). Each is offered, one at a time,
    /// a second after the windows are up: Resume, Clean Up or Leave It.
    pub fn check_interrupted_jobs(self: &Rc<Self>) {
        if self.portal || self.headless {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
            let Some(process) = weak.upgrade() else {
                return;
            };
            let Some(dir) = fm_core::fileops::journal::default_dir() else {
                return;
            };
            let jobs = fm_core::fileops::journal::interrupted_jobs(&dir);
            crate::log!("fileops", "{} interrupted job(s) found", jobs.len());
            process.offer_interrupted(jobs.into());
        });
    }

    fn offer_interrupted(
        self: &Rc<Self>,
        mut jobs: std::collections::VecDeque<fm_core::fileops::journal::InterruptedJob>,
    ) {
        let Some(job) = jobs.pop_front() else {
            return;
        };
        let Some(window) = self.focused_window_id() else {
            return;
        };
        let Some(ui) = self.window(window) else {
            return;
        };
        let weak = Rc::downgrade(self);
        let journal = job.path.clone();
        dialogs::ask_interrupted(
            &ui,
            &job.record,
            Rc::new(move |answer| {
                let Some(process) = weak.upgrade() else {
                    return;
                };
                crate::log!(
                    "fileops",
                    "interrupted job {}: {answer:?}",
                    journal.display()
                );
                let request = match answer {
                    dialogs::InterruptedAnswer::Resume => Some(Request::ResumeJob {
                        journal: journal.clone(),
                    }),
                    dialogs::InterruptedAnswer::CleanUp => Some(Request::CleanUpJob {
                        journal: journal.clone(),
                    }),
                    dialogs::InterruptedAnswer::LeaveIt => None,
                };
                if let Some(request) = request {
                    process.submit_request(window, request, false);
                }
                process.offer_interrupted(jobs.clone());
            }),
        );
    }

    /// The file-operation queue is empty (P2bn). After Keep Running, tell
    /// the person and let the application go.
    pub fn fileops_idle(self: &Rc<Self>) {
        let Some(guard) = self.keep_running.borrow_mut().take() else {
            return;
        };
        self.keep_requested.set(false);
        let summary = self
            .last_job_summary
            .borrow()
            .clone()
            .unwrap_or_else(|| "The file operation finished.".to_string());
        crate::log!("fileops", "the background job finished: {summary}");
        if let Some(application) = &self.application {
            let notification = gio::Notification::new("Gimbal Files");
            notification.set_body(Some(&summary));
            application.send_notification(Some("gimbal-files-job"), &notification);
        }
        drop(guard);
        if self.windows.borrow().is_empty() {
            self.quit_now();
        }
    }

    fn on_tab_added(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn on_tab_closed(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn on_tab_moved(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn on_group_formed(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, true);
    }

    fn on_group_dissolved(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, true);
    }

    fn on_group_renamed(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn on_focus_changed(self: &Rc<Self>, id: WindowId) {
        if let Some(ui) = self.window(id) {
            ui.preview().release_saved_override();
        }
        self.refresh(id, false);
    }

    fn on_pill_moved(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn on_layout_changed(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn on_selection_changed(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn on_navigated(self: &Rc<Self>, id: WindowId, _folder: &Path) {
        // One navigation changes the shared history for every window. Copy it
        // out first and only then notify the sidebars; no model borrow lives
        // across GTK work.
        let recent = self.recent_dirs();
        let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
        for ui in windows {
            ui.set_recent(&recent);
        }
        if let Some(ui) = self.window(id) {
            ui.preview().release_saved_override();
        }
        self.refresh(id, false);
    }

    fn on_scroll_anchor_changed(self: &Rc<Self>, id: WindowId) {
        self.refresh(id, false);
    }

    fn refresh(self: &Rc<Self>, id: WindowId, fade: bool) {
        // Both surfaces follow the model from here. A search session belongs to
        // its window's tab and folder, so it is validated before either view is
        // drawn: navigating away from a searched folder leaves no page behind,
        // in a dialog as much as in a window.
        let valid = match self.window_snapshot(id) {
            Some(window) => self.search.validate(id, &window),
            None => {
                self.search.close(id);
                false
            }
        };
        if !valid {
            if let Some(surface) = self.search_surface(id) {
                surface.search_revoked();
            }
            self.stop_search_poll_if_idle();
        }
        // A picker has no WindowUi and no header of its own: it follows the
        // model through its small nav row and grid.
        if crate::portal::picker::is_live(id) {
            crate::portal::picker::refresh(self, id);
            return;
        }
        if let Some(ui) = self.window(id) {
            if !self.suppress_header.get() {
                ui.refresh_header(fade);
            }
            ui.update_content();
        }
    }

    /// Connect the one volume service to this process: the synchronous
    /// preflight/release gate, mount-root relocation on every inventory change,
    /// and terminal unmount/eject summaries.
    fn install_volume_wiring(self: &Rc<Self>) {
        let volumes = self.volumes();
        volumes.set_gate(Rc::new(ProcessDriveGate {
            process: Rc::downgrade(self),
        }));

        let weak = Rc::downgrade(self);
        volumes.listen(Rc::new(move || {
            if let Some(process) = weak.upgrade() {
                process.volume_inventory_changed();
                true
            } else {
                false
            }
        }));

        let weak = Rc::downgrade(self);
        volumes.listen_removal(Rc::new(move |notice| {
            if let Some(process) = weak.upgrade() {
                process.removal_notice(notice);
                true
            } else {
                false
            }
        }));
    }

    fn volume_inventory_changed(self: &Rc<Self>) {
        let current = mounted_roots(&self.volumes());
        let removed: Vec<PathBuf> = {
            let known = self.known_mount_roots.borrow();
            known.difference(&current).cloned().collect()
        };
        *self.known_mount_roots.borrow_mut() = current;
        for root in removed {
            let home = self.home();
            let (relocations, windows) = {
                let mut workspace = self.workspace.borrow_mut();
                let relocations =
                    workspace.relocate_removed_mount(&root, &home, |path| path.is_dir());
                let windows: BTreeSet<WindowId> =
                    relocations.iter().map(|moved| moved.window).collect();
                (relocations, windows)
            };
            for moved in &relocations {
                crate::log!(
                    "volumes",
                    "relocated tab {} of window {} from {} to {} after {} disappeared",
                    moved.tab,
                    moved.window,
                    moved.from.display(),
                    moved.to.display(),
                    root.display()
                );
            }
            if !relocations.is_empty() {
                self.schedule_save();
            }
            for window in windows {
                self.refresh(window, false);
            }
        }
    }

    fn before_drive_removal(
        self: &Rc<Self>,
        window: WindowId,
        root: &Path,
        label: &str,
        action: DriveAction,
    ) -> Result<(), String> {
        if self
            .fileops()
            .is_some_and(|fileops| fileops.touches_root(root))
        {
            let message = format!(
                "{label} is in use by a file operation. Wait for it to finish or cancel it."
            );
            crate::log!(
                "volumes",
                "refused to {} {} for window {window}: {message}",
                action,
                label
            );
            return Err(message);
        }

        let windows: Vec<(WindowId, Rc<WindowUi>)> = self
            .windows
            .borrow()
            .iter()
            .map(|(id, ui)| (*id, ui.clone()))
            .collect();
        for (_, ui) in &windows {
            if let Some(name) = ui.preview().dirty_file_name_under(root) {
                let message = format!("Save or discard the changes to “{name}” first");
                crate::log!(
                    "volumes",
                    "refused to {} {} for window {window}: {message}",
                    action,
                    label
                );
                return Err(message);
            }
        }
        #[cfg(test)]
        if let Some((_, _, name)) = self
            .dirty_preview_overrides
            .borrow()
            .iter()
            .find(|(_, path, _)| path.starts_with(root))
        {
            let message = format!("Save or discard the changes to “{name}” first");
            crate::log!(
                "volumes",
                "refused to {} {} for window {window}: {message}",
                action,
                label
            );
            return Err(message);
        }

        // Gimbal must not be its own blocker. Release every handle it holds
        // under this mount before the backend is asked to unmount it.
        crate::folder::size::release_root(root);
        crate::log!(
            "volumes",
            "released folder-size walks under {}",
            root.display()
        );

        let closed = self.search.cancel_under(root);
        for search_window in &closed {
            if let Some(surface) = self.search_surface(*search_window) {
                surface.search_revoked();
            }
        }
        crate::log!(
            "volumes",
            "released {} search session(s) under {}",
            closed.len(),
            root.display()
        );

        let mut released_views = 0;
        for (_, ui) in &windows {
            released_views += ui.release_root(root);
        }
        crate::log!(
            "volumes",
            "released {} folder view(s), thumbnail queue(s) and preview load(s) under {}",
            released_views,
            root.display()
        );
        Ok(())
    }

    fn removal_notice(self: &Rc<Self>, notice: &crate::volumes::RemovalNotice) {
        match &notice.status {
            RemovalStatus::Ejected => {
                if let Some(ui) = self.window(notice.window) {
                    ui.show_summary(&format!("{} can be removed safely", notice.label), None);
                }
            }
            RemovalStatus::Failed {
                action,
                kind,
                detail,
            } => {
                // A terminal failure means the drive stays mounted. Rebuild
                // any listing the release step dropped so the row and tabs are
                // usable again.
                self.refresh_all_windows();
                if *kind == RemovalFailureKind::Handled {
                    return;
                }
                if *kind == RemovalFailureKind::Cancelled {
                    crate::log!(
                        "volumes",
                        "{} of {} was cancelled: {detail}",
                        action,
                        notice.label
                    );
                }
                let text = if *kind == RemovalFailureKind::Busy {
                    format!("{} is busy: another app is using files on it", notice.label)
                } else {
                    kind.short(*action).to_string()
                };
                if !text.is_empty()
                    && let Some(ui) = self.window(notice.window)
                {
                    ui.show_summary(&text, None);
                }
            }
            RemovalStatus::Pending(_) | RemovalStatus::Unmounted => {}
        }
    }

    fn refresh_all_windows(self: &Rc<Self>) {
        let windows: Vec<WindowId> = self.windows.borrow().keys().copied().collect();
        for window in windows {
            self.refresh(window, false);
        }
    }

    fn remove_device(
        self: &Rc<Self>,
        window: WindowId,
        command: &CheckedCommand,
        action: DriveAction,
    ) -> Outcome {
        let Some(device) = argument_text(command, "device") else {
            return Outcome::Failed(format!("{} needs a volume id", action.command()));
        };
        let volumes = self.volumes();
        let target = match volumes.removal_target(&device, action) {
            Ok(target) => target,
            Err(refusal) => {
                let message = format!("cannot {}: {refusal}", action);
                if let Some(ui) = self.window(window) {
                    ui.show_summary(&message, None);
                }
                return Outcome::Failed(message);
            }
        };
        let parent: Option<gtk::Window> = self
            .window(window)
            .map(|ui| ui.window().clone().upcast::<gtk::Window>());
        match volumes.remove(window, target, parent.as_ref()) {
            crate::volumes::RemovalBegin::Pending => Outcome::Done,
            crate::volumes::RemovalBegin::AlreadyPending => {
                let message = format!("{} is already running", action.pending_text());
                if let Some(ui) = self.window(window) {
                    ui.show_summary(&message, None);
                }
                Outcome::Failed(message)
            }
            crate::volumes::RemovalBegin::Busy => {
                let message = "Gimbal is already handling four drive operations".to_string();
                if let Some(ui) = self.window(window) {
                    ui.show_summary(&message, None);
                }
                Outcome::Failed(message)
            }
            crate::volumes::RemovalBegin::Refused(message) => {
                if let Some(ui) = self.window(window) {
                    ui.show_summary(&message, None);
                }
                Outcome::Failed(message)
            }
        }
    }

    fn mount_device(self: &Rc<Self>, window: WindowId, command: &CheckedCommand) -> Outcome {
        let Some(device) = argument_text(command, "device") else {
            return Outcome::Failed("drive.mount needs a volume id".to_string());
        };
        let volumes = self.volumes();
        // The id is resolved only through the shared inventory. An unknown or
        // stale id, a mounted volume, or a volume without a native unix device
        // fails here, before the backend sees anything.
        let target = match volumes.mount_target(&device) {
            Ok(target) => target,
            Err(refusal) => return Outcome::Failed(format!("cannot mount: {refusal}")),
        };
        let parent: Option<gtk::Window> = self
            .window(window)
            .map(|ui| ui.window().clone().upcast::<gtk::Window>());
        match volumes.mount(window, target, parent.as_ref()) {
            crate::volumes::MountBegin::Pending => Outcome::Done,
            crate::volumes::MountBegin::AlreadyMounted => Outcome::Done,
            crate::volumes::MountBegin::AlreadyPending => {
                Outcome::Failed("that volume is already being mounted".to_string())
            }
            crate::volumes::MountBegin::Busy => {
                Outcome::Failed("Gimbal is already mounting four volumes".to_string())
            }
        }
    }

    fn settings_change(self: &Rc<Self>, window: WindowId, command: &CheckedCommand) -> Outcome {
        // A picker has no write path to config.toml: sort and the hidden-files
        // switch apply to its own grid for the life of the dialog only.
        if crate::portal::picker::get(window).is_some() {
            return crate::portal::picker::apply_setting(self, window, command);
        }
        // The one Settings key with a runtime side effect. The registry has
        // already refused every caller but Ui before this handler is reached.
        if command.name() == "agent.set-enabled" {
            let Some(Value::Bool(enabled)) = command.get("enabled") else {
                return Outcome::Failed("agent.set-enabled needs a boolean".to_string());
            };
            let outcome = self.set_agent_enabled(*enabled);
            self.refresh_agent_status_all();
            return outcome;
        }
        // P2av: the portal switch writes the user's portals.conf, never
        // config.toml. The registry has already refused every caller but Ui.
        if command.name() == "integration.set-file-chooser" {
            let Some(Value::Bool(enabled)) = command.get("enabled") else {
                return Outcome::Failed("integration.set-file-chooser needs a boolean".to_string());
            };
            return self.set_file_chooser(*enabled);
        }
        // P2bb: a window's type cannot change after it is built, so Settings
        // offers an explicit rebuild from the same workspace model.
        if command.name() == "look.reopen-windows" {
            self.reopen_windows();
            return Outcome::Done;
        }

        let current = self
            .window_snapshot(window)
            .and_then(|window| window.tab(window.focused_tab).map(|tab| tab.folder.clone()))
            .unwrap_or_else(|| self.home());
        // config.toml is text, so a pin's path has to be.
        if command.name() == "pins.add"
            && argument_path(command, "path")
                .unwrap_or_else(|| current.clone())
                .to_str()
                .is_none()
        {
            return Outcome::Failed(
                "this folder can't be pinned: its name has letters that can't be read".to_string(),
            );
        }
        let change = {
            let config = self.config.borrow();
            config::change_for(command, config.config(), &current)
        };
        let Some(change) = change else {
            return Outcome::Failed(format!(
                "{}: no config change could be made",
                command.name()
            ));
        };
        let applied = self.config.borrow_mut().apply(change.clone());
        match applied {
            Ok(()) => {
                crate::log!("command", "{} applied", command.name());
                self.after_change(window, &change);
                Outcome::Done
            }
            Err(error) => {
                crate::log!("config", "{error}");
                Outcome::Failed(error.to_string())
            }
        }
    }

    fn after_change(self: &Rc<Self>, window: WindowId, change: &Change) {
        match change {
            Change::SetScale(_) => self.apply_scale_all(),
            Change::SetOpacity(opacity) => {
                if let Some(look) = &self.look {
                    look.set_opacity(*opacity);
                }
                for ui in self.windows.borrow().values() {
                    ui.set_opacity(*opacity);
                }
                crate::log!("opacity", "setting {opacity:.2}: blur follows live");
            }
            Change::SetTitleBar(mode) => {
                // The window's type is fixed at construction. New windows use
                // the new choice; open ones keep theirs until Reopen windows.
                crate::log!(
                    "title-bar",
                    "setting is {}; new windows follow it",
                    mode.as_str()
                );
            }
            Change::SetSidebarCollapsed { side, collapsed } => {
                if let Some(ui) = self.window(window) {
                    ui.toggle_sidebar_to(*side, *collapsed);
                }
            }
            Change::SetSidebarWidth { side, width } => {
                if let Some(ui) = self.window(window) {
                    ui.set_saved_sidebar_width(*side, *width);
                }
                crate::log!("sidebar", "saved {} width {width} design px", side.as_str());
            }
            Change::SetSection { section, state } => {
                for ui in self.windows.borrow().values() {
                    ui.set_section(*section, *state);
                }
                crate::log!(
                    "sidebar",
                    "{} section is {}",
                    section.as_str(),
                    state.as_str()
                );
            }
            Change::AddPin(_) | Change::RemovePin(_) | Change::MovePin { .. } => {
                let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
                for ui in windows {
                    ui.reload_sidebar();
                }
                crate::log!("pins", "the sidebars follow the config");
            }
            Change::SetSort { folder, by, order } => {
                match folder {
                    Some(folder) => crate::log!(
                        "sort",
                        "scope folder folder {} rule {} {}",
                        folder.display(),
                        by.as_str(),
                        order.as_str()
                    ),
                    None => crate::log!(
                        "sort",
                        "scope global folder all rule {} {}",
                        by.as_str(),
                        order.as_str()
                    ),
                }
                let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
                for ui in windows {
                    ui.sort_changed(folder.as_deref());
                }
            }
            Change::ClearFolderSort { folder } => {
                let global = self.config.borrow().config().sort.global();
                crate::log!(
                    "sort",
                    "scope folder folder {} rule global {} {}",
                    folder.display(),
                    global.by.as_str(),
                    global.order.as_str()
                );
                let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
                for ui in windows {
                    ui.sort_changed(Some(folder));
                }
            }
            Change::SetShowInFolder(enabled) => {
                crate::filemanager1::apply(*enabled);
            }
            Change::SetShowHidden(show) => {
                self.apply_show_hidden(*show);
            }
            Change::SetViewMode(mode) => {
                self.apply_view_mode(*mode);
            }
            Change::SetSplitGap(gap) => {
                let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
                for ui in &windows {
                    ui.apply_split_gap(*gap);
                    ui.header().refresh_split_gap(*gap);
                }
                crate::log!(
                    "split",
                    "pane gap set to {gap} px in {} window(s)",
                    windows.len()
                );
            }
            Change::BindHotkey { .. }
            | Change::RemoveHotkey { .. }
            | Change::ResetHotkey { .. }
            | Change::ResetAllHotkeys => {
                let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
                for ui in &windows {
                    ui.reinstall_hotkeys();
                }
                crate::log!(
                    "hotkey",
                    "reinstalled the shortcuts in {} window(s)",
                    windows.len()
                );
            }
            other => crate::log!("command", "change applied: {other:?}"),
        }
    }

    fn apply_scale_all(self: &Rc<Self>) {
        let scale = self.scale();
        if let Some(look) = &self.look {
            look.set_scale(scale);
        }
        let windows: Vec<Rc<WindowUi>> = self.windows.borrow().values().cloned().collect();
        for ui in windows {
            ui.apply_scale();
        }
    }

    pub fn handle_command(
        self: &Rc<Self>,
        window: WindowId,
        caller: Caller,
        command: &CheckedCommand,
    ) -> Outcome {
        self.last_failure.borrow_mut().take();
        crate::log!(
            "command",
            "{} via {caller} ({})",
            command.name(),
            command.effect()
        );

        // The picker's own window answers only what a file chooser needs.
        // Everything else, in particular every file effect, is refused before
        // a handler can touch the model or the disk.
        if crate::portal::picker::is_live(window)
            && let Some(refusal) = picker_refusal(command.name())
        {
            crate::log!("portal", "refused {refusal}");
            return Outcome::Failed(refusal);
        }

        // The read-only results page owns these actions. Nothing here may fall
        // through to the hidden folder selection or a preview buffer.
        let search_active = self
            .search_surface(window)
            .is_some_and(|surface| surface.search_active())
            || self.search.view(window).is_some();
        if search_active && let Some(message) = crate::search::refusal_for(command.name()) {
            // The results menu names its own archive paths. A keyboard or
            // no-argument command still never reaches the hidden folder
            // selection, because it carries no paths to check.
            if !(caller == Caller::Ui && self.names_archive_results(window, command)) {
                self.search.notice(window, message);
                if let Some(surface) = self.search_surface(window) {
                    surface.search_notice(message);
                }
                return Outcome::Failed(message.to_string());
            }
        }

        // The visible page owns these keys and actions. Nothing here may fall
        // back to the hidden folder's selection or current folder.
        if let Some(ui) = self.window(window) {
            match route_on_trash_page(command.name(), ui.trash_active()) {
                PageRoute::Files => {}
                PageRoute::SelectAll => {
                    ui.trash_select_all();
                    return Outcome::Done;
                }
                PageRoute::SelectNone => {
                    ui.trash_select_none();
                    return Outcome::Done;
                }
                PageRoute::RefreshTrash => {
                    ui.trash_refresh();
                    crate::log!("trash", "nav.refresh reloaded the Trash page");
                    return Outcome::Done;
                }
                PageRoute::BackToFiles => {
                    ui.leave_trash();
                    return Outcome::Done;
                }
                PageRoute::LeaveTrash => {
                    // An explicit destination was requested. Leave the
                    // transient page, then let this command navigate normally.
                    ui.leave_trash();
                }
                PageRoute::Refuse(message) => {
                    // Keep the visible explanation, but never report a
                    // synchronous refusal as a successful completion.
                    ui.trash_status(message);
                    crate::log!("trash", "refused {message}");
                    return Outcome::Failed(format!("refused: {message}"));
                }
            }
        }
        // Headless bridge tests have no GTK page; the same route still makes
        // the contextual refusal a typed failure.
        if self.trash_active_for_test(window)
            && let PageRoute::Refuse(message) = route_on_trash_page(command.name(), true)
        {
            crate::log!("trash", "refused {message}");
            return Outcome::Failed(format!("refused: {message}"));
        }

        // A tab inside an archive is read-only. The route is one pure function,
        // tested for every command in the catalogue. Writes and extraction
        // stop here, before any handler can touch the through-path as a real
        // filesystem path.
        let trash_page = self.window(window).is_some_and(|ui| ui.trash_active());
        if !trash_page
            && !self.focused_admin(window)
            && self.focused_archive(window).is_some()
            && let crate::folder::archive::Route::Refuse(message) =
                crate::folder::archive::route(command.name())
        {
            if let Some(ui) = self.window(window) {
                ui.show_summary(message, None);
            }
            crate::log!("archive", "refused {message}");
            return Outcome::Failed(format!("refused: {message}"));
        }

        // P2as: only a click in the Settings shortcut dialog may rebind a
        // key. The registry already refuses every other caller; this is the
        // handler's own guard, like `tab.open-as-admin`'s.
        if command.name().starts_with("hotkey.") {
            if caller != Caller::Ui {
                return Outcome::Failed(format!(
                    "{} is available only from Settings",
                    command.name()
                ));
            }
            return self.settings_change(window, command);
        }

        match command.name() {
            "file.cut" => {
                return self.put_on_clipboard(
                    window,
                    caller,
                    command,
                    clipboard::ClipboardMode::Cut,
                );
            }
            "file.copy-to-clipboard" => {
                return self.put_on_clipboard(
                    window,
                    caller,
                    command,
                    clipboard::ClipboardMode::Copy,
                );
            }
            "file.paste" => {
                self.paste(window, caller, command);
                return Outcome::Done;
            }
            "app.disk-usage" => {
                let path = argument_path(command, "path").or_else(|| self.current_folder(window));
                let Some(path) = path else {
                    return Outcome::Failed("app.disk-usage needs a folder".to_string());
                };
                return match self.launch_disk_usage(&path) {
                    Ok(()) => Outcome::Done,
                    Err(error) => Outcome::Failed(error),
                };
            }
            "app.install-with-manager" => {
                let path = argument_path(command, "path").or_else(|| self.current_folder(window));
                let Some(path) = path else {
                    return Outcome::Failed("app.install-with-manager needs a folder".to_string());
                };
                return match self.launch_install_with_manager(&path) {
                    Ok(()) => Outcome::Done,
                    Err(error) => Outcome::Failed(error),
                };
            }
            "app.settings" => {
                if !matches!(caller, Caller::Ui | Caller::Hotkey) {
                    return Outcome::Failed(
                        "app.settings is available only from the window".to_string(),
                    );
                }
                let Some(ui) = self.window(window) else {
                    return Outcome::Failed("app.settings has no window".to_string());
                };
                // Open after the background menu's popover is gone, the same
                // way the main menu opens its Settings submenu.
                let ui = ui.clone();
                glib::idle_add_local_once(move || ui.header().open_settings());
                return Outcome::Done;
            }
            "file.properties" => {
                if !matches!(caller, Caller::Ui | Caller::Hotkey) {
                    return Outcome::Failed(
                        "file.properties is available only from the window".to_string(),
                    );
                }
                let paths = argument_paths(command, "paths")
                    .filter(|paths| !paths.is_empty())
                    .unwrap_or_else(|| self.selected_paths(window));
                if paths.is_empty() {
                    return Outcome::Failed(NOTHING_SELECTED.to_string());
                }
                let Some(ui) = self.window(window) else {
                    return Outcome::Failed("file.properties has no window".to_string());
                };
                // A tab inside an archive has only the index to describe its
                // rows (P2bg). The archive's own path in the `paths` argument
                // is the empty-space menu's request for the archive summary.
                if let Some(archive) = self.focused_archive(window) {
                    let index = self.archive_cache().latest(&archive);
                    if paths.len() == 1 && paths[0] == archive {
                        properties::show_archive_summary(&ui, &archive, index);
                    } else {
                        properties::show_archive_entries(&ui, &archive, index, &paths);
                    }
                    return Outcome::Done;
                }
                let scope = if self.focused_admin(window) {
                    fm_core::admin::Scope::Admin
                } else {
                    fm_core::admin::Scope::User
                };
                properties::show(&ui, &paths, scope);
                return Outcome::Done;
            }
            "drive.mount" => return self.mount_device(window, command),
            "drive.unmount" => return self.remove_device(window, command, DriveAction::Unmount),
            "drive.eject" => return self.remove_device(window, command, DriveAction::Eject),
            "updates.set-enabled" | "updates.check" => {
                if caller != Caller::Ui {
                    return Outcome::Failed(fm_core::update::text::UI_ONLY.to_string());
                }
                return update::command(self, window, command);
            }
            // A System command that is a plain config write: settings_change
            // saves it, and after_change applies it to the running service.
            "integration.set-show-in-folder" => {
                if caller != Caller::Ui {
                    return Outcome::Failed(
                        "integration.set-show-in-folder is available only from Settings"
                            .to_string(),
                    );
                }
                return self.settings_change(window, command);
            }
            _ => {}
        }

        if self.focused_admin(window) {
            let preview_allowed = command.name().starts_with("preview.")
                && self
                    .window(window)
                    .is_some_and(|ui| ui.preview().admin_allows(command.name()));
            let (off, why) = if preview_allowed {
                (false, "")
            } else {
                match command.name() {
                    "preview.edit" | "preview.save" | "preview.save-as" | "preview.discard" => (
                        true,
                        "Preview editing is off in an administrator tab; the preview stays read-only.",
                    ),
                    "search.open" => (
                        true,
                        "Recursive search is off in an administrator tab; browse the folder instead.",
                    ),
                    _ => (false, ""),
                }
            };
            if off {
                crate::log!(
                    "admin",
                    "refused {}: the tab is an administrator tab",
                    command.name()
                );
                if let Some(ui) = self.window(window) {
                    ui.show_summary(why, None);
                }
                return Outcome::Failed(why.to_string());
            }
        }

        if command.name().starts_with("preview.") {
            return self.preview_command(window, command, caller);
        }

        if command.effect() == Effect::Files
            && let Some(outcome) = self.run_file_command(window, caller, command)
        {
            return outcome;
        }

        if command.name() == "group.open" {
            let paths = argument_paths(command, "paths").unwrap_or_default();
            return self.group_open_command(paths);
        }

        if command.name() == "file.open" {
            let paths = argument_paths(command, "paths")
                .filter(|paths| !paths.is_empty())
                .unwrap_or_else(|| self.selected_paths(window));
            if paths.is_empty() {
                return Outcome::Failed(NOTHING_SELECTED.to_string());
            }
            let admin_tab = self.focused_admin(window);
            // Entering an archive is a normal tab action. A picker keeps
            // archives as files, and an administrator tab opens one with its
            // default app because A1 reads with std::fs.
            if !admin_tab && !self.portal {
                if paths.len() == 1 {
                    let path = &paths[0];
                    if may_enter_archive(admin_tab, self.portal, path) {
                        self.nav_go_path(window, path.clone());
                        return Outcome::Done;
                    }
                    if let Some((_, inner)) = fm_core::archive::locate(path)
                        && !inner.as_os_str().is_empty()
                    {
                        if self.archive_folder_at(path) {
                            self.nav_go_path(window, path.clone());
                            return Outcome::Done;
                        }
                        return match self.open_archive_entry(window, path, None, false) {
                            Ok(()) => Outcome::Done,
                            Err(error) => Outcome::Failed(error),
                        };
                    }
                } else {
                    let entries: Vec<PathBuf> = paths
                        .iter()
                        .filter(|path| {
                            fm_core::archive::split_path(path)
                                .is_some_and(|(_, inner)| !inner.as_os_str().is_empty())
                        })
                        .cloned()
                        .collect();
                    if !entries.is_empty() {
                        if entries.len() != paths.len() {
                            return Outcome::Failed(
                                "Open archive entries and real files separately.".to_string(),
                            );
                        }
                        let mut failures = Vec::new();
                        for path in &entries {
                            if self.archive_folder_at(path) {
                                self.nav_go_path(window, path.clone());
                            } else if let Err(error) =
                                self.open_archive_entry(window, path, None, false)
                            {
                                failures.push(error);
                            }
                        }
                        return if failures.is_empty() {
                            Outcome::Done
                        } else {
                            Outcome::Failed(failures.join("; "))
                        };
                    }
                }
            }
            let current_uid = fm_core::admin::current_uid().ok();
            let mut failures = Vec::new();
            for path in paths {
                let owner = fm_core::admin::file_facts(&path).2;
                let use_admin = admin_tab
                    && owner
                        .zip(current_uid)
                        .is_some_and(|(owner, uid)| fm_core::admin::needs_admin(owner, uid));
                let result = if use_admin {
                    self.launch_file_as_admin(window, &path)
                } else {
                    self.launch_file(&path)
                };
                if let Err(error) = result {
                    failures.push(error);
                }
            }
            return if failures.is_empty() {
                Outcome::Done
            } else {
                Outcome::Failed(failures.join("; "))
            };
        }

        if command.name() == "file.open-with" {
            if caller != Caller::Ui {
                return Outcome::Failed(
                    "file.open-with is available only from the window".to_string(),
                );
            }
            let paths = argument_paths(command, "paths")
                .filter(|paths| !paths.is_empty())
                .unwrap_or_else(|| self.selected_paths(window));
            if paths.is_empty() {
                return Outcome::Failed(NOTHING_SELECTED.to_string());
            }
            let archive_entries: Vec<PathBuf> = paths
                .iter()
                .filter(|path| {
                    fm_core::archive::split_path(path)
                        .is_some_and(|(_, inner)| !inner.as_os_str().is_empty())
                })
                .cloned()
                .collect();
            if !archive_entries.is_empty() {
                if archive_entries.len() != paths.len() {
                    return Outcome::Failed(
                        "Open archive entries and real files separately.".to_string(),
                    );
                }
                // With an app chosen, extract the read-only copy and launch
                // it. Without one, fall through to the ordinary submenu: it
                // lists apps by the entry's name (the through-path has no
                // file to query) and dispatches again with `app`. Asking
                // first means the list opens where the menu was, before any
                // extraction, instead of after the job with no anchor.
                if let Some(app) = argument_text(command, "app") {
                    let mut failures = Vec::new();
                    for path in &archive_entries {
                        if let Err(error) =
                            self.open_archive_entry(window, path, Some(app.clone()), false)
                        {
                            failures.push(error);
                        }
                    }
                    return if failures.is_empty() {
                        Outcome::Done
                    } else {
                        Outcome::Failed(failures.join("; "))
                    };
                }
            }
            if let Some(folder) =
                fm_core::openwith::folder_in_selection(&paths, |path| path.is_dir())
            {
                let message = fm_core::openwith::OpenWithProblem::Folder(folder).message();
                crate::log!("openwith", "refused a folder in the selection");
                if let Some(ui) = self.window(window) {
                    ui.show_summary(&message, None);
                }
                return Outcome::Failed(message);
            }

            match argument_text(command, "app") {
                Some(app_id) => {
                    let Some(ui) = self.window(window) else {
                        return Outcome::Failed("file.open-with has no window".to_string());
                    };
                    return match openwith::launch_with(&ui, &app_id, &paths) {
                        Ok(()) => Outcome::Done,
                        Err(error) => Outcome::Failed(error),
                    };
                }
                None => {
                    // The item menu's row has no application yet: show the
                    // submenu instead of launching.
                    let Some(ui) = self.window(window) else {
                        return Outcome::Failed("file.open-with has no window".to_string());
                    };
                    let anchor = self
                        .take_openwith_anchor()
                        .unwrap_or_else(|| ui.window().clone().upcast::<gtk::Widget>());
                    // Open after this click and the closing item menu are
                    // done, never from inside the popover being torn down.
                    let ui = ui.clone();
                    glib::idle_add_local_once(move || {
                        openwith::show_submenu(&ui, &anchor, paths);
                    });
                    return Outcome::Done;
                }
            }
        }

        if command.name() == "file.set-default-app" {
            if caller != Caller::Ui {
                return Outcome::Failed(
                    "file.set-default-app is available only from the chooser".to_string(),
                );
            }
            let Some(app_id) = argument_text(command, "app") else {
                return Outcome::Failed("file.set-default-app needs an application".to_string());
            };
            let Some(content_type) = argument_text(command, "type") else {
                return Outcome::Failed("file.set-default-app needs a content type".to_string());
            };
            return match openwith::set_default_app(&app_id, &content_type) {
                Ok(()) => Outcome::Done,
                Err(error) => Outcome::Failed(error),
            };
        }

        if command.name() == "file.open-as-admin" {
            if caller != Caller::Ui {
                return Outcome::Failed(
                    "file.open-as-admin is available only from the window".to_string(),
                );
            }
            let paths = argument_paths(command, "paths")
                .filter(|paths| !paths.is_empty())
                .unwrap_or_else(|| self.selected_paths(window));
            let current_uid = match fm_core::admin::current_uid() {
                Ok(uid) => uid,
                Err(error) => return Outcome::Failed(error),
            };
            let path = match fm_core::admin::selected_admin_file(&paths, current_uid) {
                Ok(path) => path,
                Err(problem) => {
                    if let Some(ui) = self.window(window) {
                        ui.show_summary(problem.message(), None);
                    }
                    return Outcome::Failed(problem.message().to_string());
                }
            };
            return match self.launch_file_as_admin(window, &path) {
                Ok(()) => Outcome::Done,
                Err(error) => {
                    if let Some(ui) = self.window(window) {
                        ui.show_summary(&error, None);
                    }
                    Outcome::Failed(error)
                }
            };
        }
        if matches!(
            command.name(),
            "file.delete-as-admin" | "file.take-ownership" | "file.copy-as-admin"
        ) {
            return self.admin_file_command(window, caller, command);
        }
        match command.effect() {
            Effect::Settings => return self.settings_change(window, command),
            Effect::View => {}
            // The two administrator-tab commands are System (UI-only) but are
            // handled with the other tab commands below.
            Effect::System if matches!(command.name(), "tab.open-as-admin" | "tab.leave-admin") => {
            }
            _ => {
                return Outcome::Failed(format!(
                    "{} is not implemented by this version",
                    command.name()
                ));
            }
        }

        let path = argument_path(command, "path");
        let text = argument_text(command, "name").or_else(|| argument_text(command, "query"));
        let index = argument_index(command, "index");
        let group = argument_index(command, "group");
        let from = argument_index(command, "from");
        let to = argument_index(command, "to");

        match command.name() {
            "app.quit" => {
                self.request_quit();
            }
            "window.new" => {
                let result = self.workspace.borrow_mut().window_new(path);
                self.finish(result);
            }
            "window.close" => {
                if let Some(ui) = self.window(window)
                    && !ui.preview().close_allowed()
                {
                    let close_ui = Rc::downgrade(&ui);
                    let proceed: Rc<dyn Fn()> = Rc::new(move || {
                        if let Some(ui) = close_ui.upgrade() {
                            ui.close_now();
                        }
                    });
                    let cancel: Rc<dyn Fn()> = Rc::new(|| {});
                    match ui.preview().guard_close(proceed, cancel) {
                        // An existing dialog owns this close; a repeated
                        // request must never fall through and close the model.
                        CloseGuard::Waiting | CloseGuard::Busy => return Outcome::Done,
                        CloseGuard::Free => {}
                    }
                }
                // P2bl/P2bn: the last window closing while a job runs asks,
                // after the preview's own question.
                if !self.portal
                    && !self.job_close_answered.get()
                    && self.windows.borrow().len() == 1
                    && let Some(busy) = self.fileops().and_then(|fileops| fileops.busy())
                    && let Some(ui) = self.window(window)
                {
                    let weak = Rc::downgrade(self);
                    dialogs::ask_close_during_job(
                        &ui,
                        &busy,
                        Rc::new(move |answer| {
                            if let Some(process) = weak.upgrade() {
                                process.close_after_job_answer(window, answer);
                            }
                        }),
                    );
                    return Outcome::Done;
                }
                self.save_now(false);
                if let Some(window) = self.window_snapshot(window) {
                    for group in window.groups.values() {
                        for tab in group.tabs.iter().filter(|tab| tab.admin) {
                            crate::log!(
                                "admin",
                                "closed administrator tab at {} (window closed)",
                                tab.folder.display()
                            );
                        }
                    }
                }
                let result = self.workspace.borrow_mut().window_close();
                self.finish(result);
            }
            "tab.new" => {
                let was_admin = self.focused_admin(window);
                let mut result = self.workspace.borrow_mut().tab_new(path);
                if was_admin && let Ok(events) = &mut result {
                    // P2af: New Tab from an administrator tab is an ordinary
                    // tab at the same folder, never another administrator tab.
                    if let Ok(scope_events) = self.workspace.borrow_mut().tab_leave_admin() {
                        events.extend(scope_events);
                    }
                }
                self.finish(result);
            }
            "tab.open-as-admin" => {
                if caller != Caller::Ui {
                    return Outcome::Failed(
                        "tab.open-as-admin is available only from the window".to_string(),
                    );
                }
                let Some(folder) = path else {
                    return Outcome::Failed("tab.open-as-admin needs a folder".to_string());
                };
                return self.open_admin_tab(window, folder);
            }
            "tab.leave-admin" => {
                if caller != Caller::Ui {
                    return Outcome::Failed(
                        "tab.leave-admin is available only from the window".to_string(),
                    );
                }
                let folder = self.current_folder(window);
                let result = self.workspace.borrow_mut().tab_leave_admin();
                if result.as_ref().is_ok_and(|events| !events.is_empty())
                    && let Some(folder) = folder
                {
                    crate::log!("admin", "left administrator tab at {}", folder.display());
                }
                self.finish(result);
            }
            "tab.close" => {
                self.save_now(false);
                if self.focused_admin(window)
                    && let Some(folder) = self.current_folder(window)
                {
                    crate::log!("admin", "closed administrator tab at {}", folder.display());
                }
                let result = self.workspace.borrow_mut().tab_close();
                self.finish(result);
            }
            "tab.close-selected" => {
                self.save_now(false);
                let result = self.workspace.borrow_mut().tab_close_selected();
                self.finish(result);
            }
            "tab.focus" => {
                let result = match index {
                    Some(index) => self.workspace.borrow_mut().tab_focus(index),
                    None => {
                        crate::log!("command", "tab.focus needs an index");
                        return Outcome::Done;
                    }
                };
                self.finish(result);
            }
            "tab.move" => {
                let result = match (from, to) {
                    (Some(from), Some(to)) => self.workspace.borrow_mut().tab_move(from, to),
                    _ => {
                        crate::log!("command", "tab.move needs from and to");
                        return Outcome::Done;
                    }
                };
                self.finish(result);
            }
            "tab.open-in-new-window" => {
                self.save_now(false);
                let result = self.workspace.borrow_mut().tab_open_in_new_window();
                self.finish(result);
            }
            "tab.open-in-own-tab" => {
                let target = self
                    .workspace
                    .borrow()
                    .focused()
                    .map(|window| window.focused_tab);
                let result = match target {
                    Some(tab) => self.workspace.borrow_mut().tab_open_in_own_tab(tab),
                    None => Err(fm_core::workspace::WorkspaceError::NoWindow),
                };
                self.finish(result);
            }
            "group.split" => {
                let result = self.workspace.borrow_mut().group_split();
                self.finish(result);
            }
            "group.close" => {
                self.save_now(false);
                let result = self.workspace.borrow_mut().group_close();
                self.finish(result);
            }
            "group.rename" => {
                let result = match text {
                    Some(name) => self.workspace.borrow_mut().group_rename(&name),
                    None => {
                        crate::log!("command", "group.rename needs a name");
                        return Outcome::Done;
                    }
                };
                self.finish(result);
            }
            "group.add-tab" => {
                let result = match group {
                    Some(group) => self.workspace.borrow_mut().group_add_tab(group),
                    None => {
                        crate::log!("command", "group.add-tab needs a group");
                        return Outcome::Done;
                    }
                };
                self.finish(result);
            }
            // P2bp: Gimbal Text's column commands.
            "split.add-column" => {
                let result = self.workspace.borrow_mut().split_add_column();
                self.finish(result);
            }
            "split.move-tile-left"
            | "split.move-tile-right"
            | "split.move-tile-up"
            | "split.move-tile-down" => {
                let direction = split_direction(command.name());
                let result = self.workspace.borrow_mut().split_move_tile(direction);
                self.finish(result);
            }
            "split.focus-left" | "split.focus-right" | "split.focus-up" | "split.focus-down" => {
                let direction = split_direction(command.name());
                let result = self.workspace.borrow_mut().split_focus(direction);
                self.finish(result);
            }
            "split.focus-previous" | "split.focus-next" => {
                let result = self
                    .workspace
                    .borrow_mut()
                    .split_focus_reading(command.name() == "split.focus-next");
                self.finish(result);
            }
            "picker.accept" => {
                let Some(picker) = crate::portal::picker::get(window) else {
                    return Outcome::Failed("there is no picker window to accept".to_string());
                };
                return picker.accept();
            }
            "picker.cancel" => {
                let Some(picker) = crate::portal::picker::get(window) else {
                    return Outcome::Failed("there is no picker window to cancel".to_string());
                };
                return picker.cancel();
            }
            "nav.go" => {
                // Search activation and the agent's worker-resolved path
                // arrive as one-shot typed evidence. Search additionally binds
                // it to this caller and to the exact text the registry just
                // validated; a mismatched payload fails instead of falling
                // back to a different path or a GTK-thread lookup.
                let target = if let Some(evidence) = self.take_pending_nav() {
                    if !evidence.matches(caller, command) {
                        return Outcome::Failed(
                            "the navigation target changed before it was opened".to_string(),
                        );
                    }
                    #[cfg(test)]
                    self.native_nav_evidence_uses
                        .set(self.native_nav_evidence_uses.get() + 1);
                    Some((evidence.folder, evidence.select))
                } else {
                    let Some(path) = path else {
                        return Outcome::Failed("the navigation target does not exist".to_string());
                    };
                    if path.is_dir() {
                        Some((path, None))
                    } else if !self.focused_admin(window)
                        && fm_core::archive::locate(&path).is_some()
                    {
                        // The archive's own file, or a folder inside it. An
                        // administrator tab never enters an archive: A1 reads
                        // with std::fs, not through admin://.
                        Some((path, None))
                    } else if path.is_file() {
                        let parent = path
                            .parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| PathBuf::from("/"));
                        let name = path.file_name().map(std::ffi::OsString::from);
                        Some((parent, name))
                    } else {
                        None
                    }
                };
                let Some((folder, select)) = target else {
                    return Outcome::Failed("the navigation target does not exist".to_string());
                };
                let result = self.workspace.borrow_mut().nav_go(folder, select);
                self.finish(result);
            }
            "nav.back" => {
                let trash_active = self.window(window).is_some_and(|ui| ui.trash_active());
                if !back_consumes_history(trash_active) {
                    if let Some(ui) = self.window(window) {
                        ui.leave_trash();
                    }
                    return Outcome::Done;
                }
                if let Some(ui) = self.window(window) {
                    ui.arm_anchor_restore();
                }
                let result = self.workspace.borrow_mut().nav_back();
                if result.as_ref().map_or(true, Vec::is_empty)
                    && let Some(ui) = self.window(window)
                {
                    ui.clear_anchor_restore();
                }
                self.finish(result);
            }
            "nav.forward" => {
                if let Some(ui) = self.window(window) {
                    ui.arm_anchor_restore();
                }
                let result = self.workspace.borrow_mut().nav_forward();
                if result.as_ref().map_or(true, Vec::is_empty)
                    && let Some(ui) = self.window(window)
                {
                    ui.clear_anchor_restore();
                }
                self.finish(result);
            }
            "nav.up" => {
                let result = self.workspace.borrow_mut().nav_up();
                self.finish(result);
            }
            "nav.refresh" => {
                let search_visible = self
                    .search_surface(window)
                    .is_some_and(|surface| surface.search_active());
                if search_visible || self.search.view(window).is_some() {
                    self.restart_search(window);
                    crate::log!("search", "nav.refresh restarted the visible query");
                } else if let Some(picker) = crate::portal::picker::get(window) {
                    picker.reload();
                    crate::log!("folder", "nav.refresh reloaded the picker listing");
                } else if let Some(ui) = self.window(window) {
                    ui.reload_folder();
                    crate::log!("folder", "nav.refresh reloaded the listing");
                }
            }
            "nav.focus-path" => {
                if let Some(ui) = self.window(window) {
                    ui.focus_path();
                } else if let Some(picker) = crate::portal::picker::get(window) {
                    picker.focus_path();
                }
            }
            "search.open" => {
                let surface = self.search_surface(window);
                if let Some(query) = text {
                    if let Some(surface) = &surface {
                        surface.open_search(Some(&query));
                    }
                    let Some((tab, root)) = self.search_target(window) else {
                        let message = "There is no folder to search.".to_string();
                        if let Some(surface) = &surface {
                            surface.search_message(&message);
                        }
                        return Outcome::Failed(message);
                    };
                    // The surface says which of its matches are worth ranking:
                    // no surface, and no main window, filter nothing.
                    let filter = surface.as_ref().and_then(|surface| surface.search_filter());
                    let submitted = match self.archive_search_for(&root) {
                        Some(archive) => self
                            .search
                            .submit_in_archive(window, tab, root, query, filter, archive),
                        None => self.search.submit(window, tab, root, query, filter),
                    };
                    match submitted {
                        Ok(view) => {
                            crate::log!(
                                "search",
                                "submission generation {} window {} tab {:?} root {} query {} scalar(s)",
                                view.generation,
                                window,
                                tab,
                                view.root.display(),
                                view.query.chars().count()
                            );
                            if let Some(surface) = &surface {
                                surface.begin_search(&view);
                            }
                            self.ensure_search_poll();
                        }
                        Err(message) => {
                            if let Some(surface) = &surface {
                                surface.search_message(&message);
                            }
                            crate::log!("search", "{message}");
                            return Outcome::Failed(message);
                        }
                    }
                } else if let Some(surface) = &surface {
                    surface.open_search(None);
                }
            }
            "selection.all" => {
                let names = match self.window(window) {
                    Some(ui) => ui.listed_names(),
                    // A picker's grid is not in `windows`; it is its only
                    // listing, so it is the names Select All acts on.
                    None => crate::portal::picker::listed_names(window).unwrap_or_default(),
                };
                self.selection_all(window, &names);
            }
            "selection.none" => {
                self.selection_none(window);
            }
            "trash.open" => {
                self.close_search(window);
                if let Some(ui) = self.window(window) {
                    ui.open_trash();
                }
            }
            _ => {
                return Outcome::Failed(format!(
                    "{} is not implemented by this version",
                    command.name()
                ));
            }
        }
        match self.last_failure.borrow_mut().take() {
            Some(message) => Outcome::Failed(message),
            None => Outcome::Done,
        }
    }

    fn preview_command(
        self: &Rc<Self>,
        window: WindowId,
        command: &CheckedCommand,
        caller: Caller,
    ) -> Outcome {
        let Some(ui) = self.window(window) else {
            return Outcome::Done;
        };
        match command.name() {
            "preview.edit" => ui.preview().begin_edit(caller),
            "preview.discard" => ui.preview().discard(),
            "preview.save" => {
                if command.dry_run() {
                    return Outcome::DryRun(ui.preview().save_plan(None));
                }
                ui.preview().save(caller);
            }
            "preview.save-as" => {
                let Some(path) = argument_path(command, "path") else {
                    crate::log!("preview", "preview.save-as needs a path");
                    return Outcome::Done;
                };
                if command.dry_run() {
                    return Outcome::DryRun(ui.preview().save_plan(Some(&path)));
                }
                ui.preview().save_as(caller, path);
            }
            _ => return Outcome::Done,
        }
        Outcome::Done
    }

    // The arms share one "fill only when the argument is absent" shape; a
    // match guard would hide which context argument each command gets.
    #[allow(clippy::collapsible_match)]
    fn filled_invocation(
        &self,
        window: WindowId,
        caller: Caller,
        command: &CheckedCommand,
    ) -> Invocation {
        let mut arguments: Vec<(String, OsString)> = Vec::new();
        for argument in command.arguments() {
            match &argument.value {
                Value::Paths(paths) => {
                    arguments.extend(paths.iter().map(|path| path_arg(argument.name, path)));
                }
                Value::TrashItems(items) => {
                    for item in items {
                        arguments.push((argument.name.to_string(), item.as_str().into()));
                    }
                }
                Value::Path(path) => arguments.push(path_arg(argument.name, path)),
                value => arguments.push((argument.name.to_string(), value.to_string().into())),
            }
        }

        if matches!(caller, Caller::Ui | Caller::Hotkey) {
            match command.name() {
                "file.trash"
                | "file.copy"
                | "file.move"
                | "file.cut"
                | "file.copy-to-clipboard" => {
                    if command.get("paths").is_none() {
                        arguments.extend(path_args(&self.selected_paths(window)));
                    }
                }
                "file.rename" => {
                    if command.get("path").is_none()
                        && let Some(path) = self.selected_paths(window).first()
                    {
                        arguments.push(path_arg("path", path));
                    }
                }
                "file.new-folder" | "file.new-file" | "file.paste" => {
                    if command.get("in").is_none()
                        && let Some(folder) = self.current_folder(window)
                    {
                        arguments.push(path_arg("in", &folder));
                    }
                }
                _ => {}
            }
        }

        Invocation::with_paths(command.name(), arguments)
    }

    fn request_from_command(
        &self,
        window: WindowId,
        caller: Caller,
        command: &CheckedCommand,
    ) -> Result<Option<Request>, String> {
        let invocation = self.filled_invocation(window, caller, command);
        let checked = Registry::new()
            .validate(caller, &invocation)
            .map_err(|error| error.to_string())?;
        let request = fm_core::fileops::request_for(&checked).map_err(|error| match error {
            // Only the selection fills these, so there is none.
            fm_core::fileops::RequestError::MissingArgument("path" | "paths") => {
                NOTHING_SELECTED.to_string()
            }
            error => error.to_string(),
        })?;
        // The tab a file operation acts on owns its access. A move or copy
        // started here names a destination elsewhere, which stays the user's
        // own path unless the operation is a paste into this tab.
        let scope = if self.focused_admin(window) {
            fm_core::admin::Scope::Admin
        } else {
            fm_core::admin::Scope::User
        };
        Ok(request.map(|request| request.with_scopes(scope, fm_core::admin::Scope::User)))
    }

    fn run_file_command(
        self: &Rc<Self>,
        window: WindowId,
        caller: Caller,
        command: &CheckedCommand,
    ) -> Option<Outcome> {
        // Several archives are one job each, queued in order. A `Request`
        // names one archive, so the UI splits them before the worker; the CLI
        // and agent are given the one-archive rule by `request_for`.
        if command.name() == "file.extract" && caller == Caller::Ui && !command.dry_run() {
            let archives = argument_paths(command, "paths").unwrap_or_default();
            if archives.len() > 1 {
                let to = argument_path(command, "to");
                let scope = if self.focused_admin(window) {
                    fm_core::admin::Scope::Admin
                } else {
                    fm_core::admin::Scope::User
                };
                let mut submitted = 0;
                for archive in archives {
                    let destination = to.clone().or_else(|| {
                        archive
                            .parent()
                            .map(Path::to_path_buf)
                            .or_else(|| Some(PathBuf::from("/")))
                    });
                    let Some(destination) = destination else {
                        continue;
                    };
                    if self
                        .submit_request(
                            window,
                            Request::Extract {
                                archive,
                                entries: Vec::new(),
                                to: destination,
                                wrap: None,
                                scope,
                            },
                            false,
                        )
                        .is_some()
                    {
                        submitted += 1;
                    }
                }
                crate::log!("fileops", "queued {submitted} archive extraction(s)");
                return Some(if submitted > 0 {
                    Outcome::Done
                } else {
                    Outcome::Failed("the file-operation worker is unavailable".to_string())
                });
            }
        }

        let request = if command.name() == "trash.delete-permanently" {
            match self.take_trash_delete_for(command) {
                Ok(items) => Request::DeleteSelected { items },
                Err(error) => {
                    crate::log!("fileops", "{}: {error}", command.name());
                    if let Some(ui) = self.window(window) {
                        ui.trash_status(&format!("Could not delete permanently: {error}"));
                    }
                    return Some(Outcome::Failed(error));
                }
            }
        } else {
            match self.request_from_command(window, caller, command) {
                Ok(Some(request)) => request,
                Ok(None) => return None,
                Err(error) => {
                    crate::log!("fileops", "{}: {error}", command.name());
                    return Some(Outcome::Failed(error));
                }
            }
        };

        // P2bl: Delete on a trash folder, or on something inside one,
        // explains and offers the Trash page instead of failing with GIO's
        // "Invalid argument". Nothing of the selection is trashed.
        if let fm_core::fileops::Request::Trash { paths, .. } = &request
            && !command.dry_run()
        {
            let uid = process_uid();
            let data_home = gtk::glib::user_data_dir();
            let found = paths.iter().find_map(|path| {
                fm_core::fileops::space::trash_location(path, &data_home, uid)
                    .map(|location| (path.clone(), location))
            });
            if let Some((path, location)) = found {
                crate::log!(
                    "fileops",
                    "refused trash of a trash location {}",
                    path.display()
                );
                if matches!(caller, Caller::Ui | Caller::Hotkey)
                    && let Some(ui) = self.window(window)
                {
                    let volume = fm_core::fileops::space::volume_name(&location.trash);
                    let weak = Rc::downgrade(self);
                    dialogs::explain_trash_folder(
                        &ui,
                        &volume,
                        location.inside || paths.len() > 1,
                        Rc::new(move || {
                            if let Some(process) = weak.upgrade() {
                                process.open_trash(window);
                            }
                        }),
                    );
                    return Some(Outcome::Done);
                }
                return Some(Outcome::Failed(format!(
                    "{} is in a trash folder; use the Trash page",
                    path.display()
                )));
            }
        }

        // Administrator tabs ask before irreversible work. Delete is a
        // permanent delete there; a move out of the tab's folder tree is the
        // other operation this path can see before the worker plans it.
        if self.focused_admin(window) && !command.dry_run() {
            match &request {
                fm_core::fileops::Request::Trash { paths, .. } => {
                    let names: Vec<String> = paths
                        .iter()
                        .filter_map(|path| path.file_name())
                        .map(|name| name.to_string_lossy().into_owned())
                        .collect();
                    let paths = paths.clone();
                    if let Some(ui) = self.window(window) {
                        let weak = Rc::downgrade(self);
                        dialogs::confirm_admin_delete(
                            &ui,
                            &names,
                            Rc::new(move |confirmed| {
                                if !confirmed {
                                    return;
                                }
                                let Some(process) = weak.upgrade() else {
                                    return;
                                };
                                process.submit_admin_permanent(window, &paths);
                            }),
                        );
                    }
                    return Some(Outcome::Done);
                }
                fm_core::fileops::Request::Move { paths, to, .. } => {
                    let tree = self
                        .current_folder(window)
                        .unwrap_or_else(|| PathBuf::from("/"));
                    if !to.starts_with(&tree) {
                        let names: Vec<String> = paths
                            .iter()
                            .filter_map(|path| path.file_name())
                            .map(|name| name.to_string_lossy().into_owned())
                            .collect();
                        let shown = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                        if let Some(ui) = self.window(window) {
                            let weak = Rc::downgrade(self);
                            let request = request.clone();
                            dialogs::confirm_admin(
                                &ui,
                                "Move outside the administrator folder?",
                                &format!(
                                    "{shown} will be moved to {}. The tab's access still applies.",
                                    to.display()
                                ),
                                "Move",
                                Rc::new(move |confirmed| {
                                    if !confirmed {
                                        return;
                                    }
                                    let Some(process) = weak.upgrade() else {
                                        return;
                                    };
                                    process.submit_request(window, request.clone(), false);
                                }),
                            );
                        }
                        return Some(Outcome::Done);
                    }
                }
                _ => {}
            }
        }

        if command.dry_run() {
            // Every plan is built on the worker. The UI only logs the eventual
            // result through `fileop_dry_run`; GTK never plans a file request.
            if let Some(fileops) = self.fileops() {
                let id = fileops.submit_dry_run(window, request, None);
                self.command_job.set(Some(id));
                crate::log!("fileops", "{} dry run queued as job {id}", command.name());
                return Some(Outcome::Done);
            }
            return Some(Outcome::Failed(
                "the file-operation worker is unavailable".to_string(),
            ));
        }

        if let Some(fileops) = self.fileops() {
            if !fileops.can_accept() {
                return Some(Outcome::Failed(
                    "too many file jobs are already waiting".to_string(),
                ));
            }
            let ui_job = self.pending_authorization.borrow().is_none();
            let authorization = self.take_pending_authorization();
            if ui_job {
                let fileops_gate = fileops.clone();
                let request_gate = request.clone();
                let process = self.clone();
                let name = command.name().to_string();
                let run = Rc::new(move || {
                    let id = fileops_gate.submit(window, request_gate.clone(), false, None);
                    process.command_job.set(Some(id));
                    crate::log!("fileops", "{name} queued as job {id}");
                });
                if self.gate_archive_password(window, &request, run) {
                    return Some(Outcome::Done);
                }
            }
            let id = fileops.submit(window, request, false, authorization);
            self.command_job.set(Some(id));
            crate::log!("fileops", "{} queued as job {id}", command.name());
        }
        Some(Outcome::Done)
    }

    fn submit_request(
        self: &Rc<Self>,
        window: WindowId,
        request: Request,
        clear_clipboard: bool,
    ) -> Option<u64> {
        let fileops = self.fileops()?;
        if !fileops.can_accept() {
            crate::log!("fileops", "too many file jobs are already waiting");
            return None;
        }
        let settle = fileops.clone();
        let settle_request = request.clone();
        let run = Rc::new(move || {
            settle.submit(window, settle_request.clone(), clear_clipboard, None);
        });
        if self.gate_archive_password(window, &request, run) {
            // The request is parked on the password dialog; the caller only
            // uses `is_some` to count an accepted request.
            return Some(0);
        }
        Some(fileops.submit(window, request, clear_clipboard, None))
    }

    fn submit_admin_permanent(self: &Rc<Self>, window: WindowId, paths: &[PathBuf]) -> Option<u64> {
        self.submit_request(
            window,
            Request::DeletePermanent {
                paths: paths.to_vec(),
                scope: fm_core::admin::Scope::Admin,
                helper: false,
            },
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_paste_job(
        self: &Rc<Self>,
        window: WindowId,
        request: Request,
        mode: clipboard::ClipboardMode,
        dry_run: bool,
        authorization: Option<crate::agent::JobAuthorization>,
        reserved: Option<String>,
    ) -> Option<u64> {
        let fileops = self.fileops()?;
        if !fileops.can_accept() {
            crate::log!("fileops", "too many file jobs are already waiting");
            return None;
        }
        let id = if dry_run {
            let id = fileops.submit_dry_run(window, request, authorization);
            crate::log!("fileops", "paste dry run queued as job {id}");
            id
        } else {
            let id = fileops.submit(
                window,
                request,
                clipboard::clear_after_cut(mode),
                authorization,
            );
            crate::log!("fileops", "paste ({}): job {id}", mode.as_str());
            id
        };
        if let Some(token) = &reserved {
            let running = fileops.current_id() == Some(id);
            crate::agent::attach_fileops(self, token, id, running);
        }
        Some(id)
    }

    fn put_on_clipboard(
        self: &Rc<Self>,
        window: WindowId,
        caller: Caller,
        command: &CheckedCommand,
        mode: clipboard::ClipboardMode,
    ) -> Outcome {
        let paths = argument_paths(command, "paths")
            .filter(|paths| !paths.is_empty())
            .unwrap_or_else(|| {
                if matches!(caller, Caller::Ui | Caller::Hotkey) {
                    self.selected_paths(window)
                } else {
                    Vec::new()
                }
            });
        if paths.is_empty() {
            return Outcome::Failed(NOTHING_SELECTED.to_string());
        }
        let Some(ui) = self.window(window) else {
            return Outcome::Failed("the target window is gone".to_string());
        };
        // Inside an archive the clipboard carries Gimbal's own provider: a
        // Gimbal paste reads the private value and becomes an Extract, while
        // another app asks for `text/uri-list` and gets cache copies.
        if let Some(archive) = self.focused_archive(window) {
            let index = self.archive_cache().latest(&archive);
            let Some(export) = crate::archive_export::ArchiveExport::new(
                archive,
                index.as_deref(),
                &paths,
                true,
                Rc::downgrade(self),
                window,
            ) else {
                return Outcome::Failed("the archive selection could not be copied".to_string());
            };
            if export.shows_too_large() {
                ui.show_summary(crate::archive_export::TOO_LARGE, None);
            }
            return match clipboard::write_archive_entries(&ui.display(), export.upcast_ref()) {
                Ok(()) => {
                    crate::log!(
                        "fileops",
                        "put {} archive entr(y/ies) on the clipboard",
                        paths.len()
                    );
                    Outcome::Done
                }
                Err(error) => {
                    crate::log!("fileops", "clipboard: {error}");
                    Outcome::Failed(error)
                }
            };
        }
        match clipboard::write(&ui.display(), mode, &paths) {
            Ok(()) => {
                crate::log!(
                    "fileops",
                    "{} put {} item(s) on the clipboard",
                    mode.as_str(),
                    paths.len()
                );
                Outcome::Done
            }
            Err(error) => {
                crate::log!("fileops", "clipboard: {error}");
                Outcome::Failed(error)
            }
        }
    }

    /// A paste that did nothing: an agent's job hears why, and so does the
    /// person who pressed the key.
    fn paste_failed(
        self: &Rc<Self>,
        window: WindowId,
        caller: Caller,
        reserved: &Option<String>,
        message: String,
    ) {
        crate::log!("fileops", "paste: {message}");
        if let Some(token) = reserved {
            crate::agent::fail_job(self, token, message);
        } else if matches!(caller, Caller::Ui | Caller::Hotkey)
            && let Some(ui) = self.window(window)
        {
            ui.show_summary(&format!("Nothing was pasted: {message}"), None);
        }
    }

    fn paste(self: &Rc<Self>, window: WindowId, caller: Caller, command: &CheckedCommand) {
        let authorization = if caller == Caller::Agent {
            self.take_pending_authorization()
        } else {
            None
        };
        let reserved = if caller == Caller::Agent {
            self.take_reserved_job()
        } else {
            None
        };
        let fail = |message: String| self.paste_failed(window, caller, &reserved, message);

        let folder = argument_path(command, "in").or_else(|| {
            if matches!(caller, Caller::Ui | Caller::Hotkey) {
                self.current_folder(window)
            } else {
                None
            }
        });
        let Some(folder) = folder else {
            fail("file.paste has no folder".to_string());
            return;
        };
        if fm_core::archive::split_path(&folder).is_some() {
            fail(crate::folder::archive::READ_ONLY.to_string());
            return;
        }
        if caller == Caller::Agent && authorization.is_none() {
            fail("local automation is off".to_string());
            return;
        }
        let dry_run = command.dry_run();
        // A headless bridge test injects a reader; production passes the real
        // window display. The paste effect targets the command's explicit
        // folder, not a focused tab.
        let display = self.window(window).map(|ui| ui.display());
        let reader = self.clipboard_reader();
        let weak = Rc::downgrade(self);
        reader.read(
            display.as_ref(),
            Box::new(move |result| {
                let Some(process) = weak.upgrade() else {
                    return;
                };
                let fail =
                    |message: String| process.paste_failed(window, caller, &reserved, message);
                // A callback from an earlier enable cycle has no authority,
                // even if it arrived after another On.
                if !crate::agent::clipboard_callback_allowed(&authorization) {
                    fail(
                        "local automation was turned off before the clipboard read finished"
                            .to_string(),
                    );
                    return;
                }
                let payload = match result {
                    Ok(payload) => payload,
                    Err(error) => {
                        fail(error);
                        return;
                    }
                };
                let paths: Vec<PathBuf> = payload
                    .uris
                    .iter()
                    .filter_map(|uri| gio::File::for_uri(uri).path())
                    .collect();
                if paths.is_empty() {
                    fail("the clipboard has no local files".to_string());
                    return;
                }
                if payload.archive_entries {
                    let admin = process
                        .window_snapshot(window)
                        .and_then(|window| {
                            let tab = window.focused_tab;
                            window.tab(tab).map(|tab| tab.admin)
                        })
                        .unwrap_or(false);
                    let scope = if admin {
                        fm_core::admin::Scope::Admin
                    } else {
                        fm_core::admin::Scope::User
                    };
                    let request = match fm_core::fileops::classify_copy_sources(&paths) {
                        Ok(fm_core::fileops::CopySources::Archive { archive, entries }) => {
                            Request::Extract {
                                archive,
                                entries,
                                to: folder.clone(),
                                wrap: None,
                                scope,
                            }
                        }
                        Ok(fm_core::fileops::CopySources::Files(_)) => {
                            fail(
                                "the clipboard's archive entries are no longer inside an archive"
                                    .to_string(),
                            );
                            return;
                        }
                        Err(error) => {
                            fail(error);
                            return;
                        }
                    };
                    if authorization.is_none() {
                        let settle = process.clone();
                        let gate_request = request.clone();
                        let gate_reserved = reserved.clone();
                        let run = Rc::new(move || {
                            if settle
                                .submit_paste_job(
                                    window,
                                    gate_request.clone(),
                                    clipboard::ClipboardMode::Copy,
                                    dry_run,
                                    None,
                                    gate_reserved.clone(),
                                )
                                .is_none()
                            {
                                crate::log!("fileops", "the file-operation worker is unavailable");
                            }
                        });
                        if process.gate_archive_password(window, &request, run) {
                            return;
                        }
                    }
                    if process
                        .submit_paste_job(
                            window,
                            request,
                            clipboard::ClipboardMode::Copy,
                            dry_run,
                            authorization.clone(),
                            reserved.clone(),
                        )
                        .is_none()
                    {
                        fail("the file-operation worker is unavailable".to_string());
                    }
                    return;
                }
                let paste_names: Vec<String> = paths
                    .iter()
                    .filter_map(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .collect();
                let admin = process
                    .window_snapshot(window)
                    .and_then(|window| {
                        let tab = window.focused_tab;
                        window.tab(tab).map(|tab| tab.admin)
                    })
                    .unwrap_or(false);
                let scope = if admin {
                    fm_core::admin::Scope::Admin
                } else {
                    fm_core::admin::Scope::User
                };
                // A paste can carry files cut or copied from an administrator
                // tab. Only sources this user can't read (or, for a cut, can't
                // delete) use the administrator backend; a readable root-owned
                // file copies as the user, with no mount or password prompt.
                let cut = payload.mode == clipboard::ClipboardMode::Cut;
                let source_scope = fm_core::admin::paste_source_scope(
                    paths.iter().map(|path| source_access(path)),
                    cut,
                );
                // P2bs: only while the administrator location is already open
                // (an administrator tab this session). Otherwise planning
                // through an unmounted `admin://` called the file "missing";
                // as the user, a small job names the file it can't read and a
                // big one asks, offering Copy as Administrator.
                let source_scope = if process.admin_mounted.get() {
                    source_scope
                } else {
                    fm_core::admin::Scope::User
                };
                let request = match payload.mode {
                    clipboard::ClipboardMode::Cut => Request::Move {
                        paths,
                        to: folder.clone(),
                        scope: source_scope,
                        target_scope: scope,
                    },
                    clipboard::ClipboardMode::Copy => Request::Copy {
                        paths,
                        to: folder.clone(),
                        scope: source_scope,
                        target_scope: scope,
                        helper: false,
                    },
                };
                let mode = payload.mode;
                let tree = process
                    .current_folder(window)
                    .unwrap_or_else(|| PathBuf::from("/"));
                let asks_move_out = scope == fm_core::admin::Scope::Admin
                    && mode == clipboard::ClipboardMode::Cut
                    && !folder.starts_with(&tree);
                if asks_move_out && !dry_run {
                    let shown = paste_names
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    if let Some(ui) = process.window(window) {
                        let submit_process = process.clone();
                        let submit_request = request.clone();
                        let submit_authorization = authorization.clone();
                        let submit_reserved = reserved.clone();
                        dialogs::confirm_admin(
                            &ui,
                            "Move outside the administrator folder?",
                            &format!(
                                "{shown} will be moved to {}. The tab's access still applies.",
                                folder.display()
                            ),
                            "Move",
                            Rc::new(move |confirmed| {
                                if confirmed {
                                    submit_process.submit_paste_job(
                                        window,
                                        submit_request.clone(),
                                        mode,
                                        false,
                                        submit_authorization.clone(),
                                        submit_reserved.clone(),
                                    );
                                }
                            }),
                        );
                    }
                    return;
                }
                if process
                    .submit_paste_job(
                        window,
                        request,
                        mode,
                        dry_run,
                        authorization.clone(),
                        reserved.clone(),
                    )
                    .is_none()
                {
                    fail("the file-operation worker is unavailable".to_string());
                }
            }),
        );
    }

    fn current_folder(&self, window: WindowId) -> Option<PathBuf> {
        self.window_snapshot(window)
            .and_then(|window| window.tab(window.focused_tab).map(|tab| tab.folder.clone()))
    }

    pub fn clipboard_has_files(&self, window: WindowId) -> bool {
        self.window(window)
            .is_some_and(|ui| clipboard::display_has_files(&ui.display()))
    }

    /// A right press on a grid cell. The tile is focused first; an unselected
    /// item becomes the selection before the menu opens.
    pub fn right_click_item(
        self: &Rc<Self>,
        window: WindowId,
        tab: Option<TabId>,
        name: OsString,
        anchor: &gtk::Widget,
    ) {
        self.focus_model_window(window);
        let selected = self.window_snapshot(window).is_some_and(|window| {
            let tab = tab
                .and_then(|tab| window.tab(tab))
                .or_else(|| window.tab(window.focused_tab));
            tab.is_some_and(|tab| tab.selection.names.contains(&name))
        });
        if selected {
            if let Some(tab) = tab {
                let result = self.workspace.borrow_mut().focus_tab(tab);
                self.finish(result);
            }
        } else {
            self.file_click_tab(window, tab, ClickRequest::Plain(name));
        }

        let paths = self.selected_paths(window);
        let in_archive = self.focused_archive(window).is_some();
        let items: Vec<fileops::ItemInfo> = if in_archive {
            paths
                .iter()
                .map(|path| {
                    let is_dir = self.archive_folder_at(path);
                    fileops::ItemInfo {
                        path: path.clone(),
                        is_dir,
                        is_file: !is_dir,
                        is_archive: false,
                        browse_contents: false,
                        owner_uid: None,
                    }
                })
                .collect()
        } else {
            paths
                .iter()
                .map(|path| {
                    let (is_dir, is_file, owner_uid) = fm_core::admin::file_facts(path);
                    let is_archive = is_file && !is_dir && fm_core::archive::is_archive_file(path);
                    fileops::ItemInfo {
                        path: path.clone(),
                        is_dir,
                        is_file,
                        is_archive,
                        browse_contents: is_archive
                            && paths.len() == 1
                            && !fm_core::archive::opens_as_folder(path),
                        owner_uid,
                    }
                })
                .collect()
        };
        if let Some(ui) = self.window(window) {
            let baobab = self
                .fileops()
                .as_ref()
                .is_some_and(|fileops| fileops.baobab_available());
            *self.openwith_anchor.borrow_mut() = Some(anchor.clone());
            let menu = if in_archive {
                menus::archive_item_menu(items.len() == 1 && items[0].is_dir, &paths)
            } else {
                menus::item_menu_for(
                    &items,
                    fm_core::admin::current_uid().ok(),
                    self.focused_admin(window),
                    baobab,
                    ui.trash_active(),
                    self.portal,
                )
            };
            dialogs::show_menu(&ui, "item menu", anchor, &menu, None);
        }
    }

    /// A right press on empty grid space.
    pub fn right_click_background(
        self: &Rc<Self>,
        window: WindowId,
        tab: Option<TabId>,
        folder: PathBuf,
        anchor: &gtk::Widget,
        at: (f64, f64),
    ) {
        self.focus_model_window(window);
        if let Some(tab) = tab {
            let result = self.workspace.borrow_mut().focus_tab(tab);
            self.finish(result);
        }
        let fileops = self.fileops();
        let undo = fileops.as_ref().and_then(|fileops| fileops.undo_summary());
        let baobab = fileops
            .as_ref()
            .is_some_and(|fileops| fileops.baobab_available());
        let has_files = self.clipboard_has_files(window);
        let current_uid = fm_core::admin::current_uid().ok();
        let needs_admin =
            current_uid.is_some_and(|uid| fm_core::admin::folder_needs_admin(&folder, uid));
        let in_archive = self.focused_archive(window).is_some();
        let items = if in_archive {
            let archive = self
                .focused_archive(window)
                .unwrap_or_else(|| folder.clone());
            menus::archive_background_menu(
                self.show_hidden(),
                self.view_mode() == fm_core::config::ViewMode::List,
                &archive,
            )
        } else {
            menus::background_menu_in_scope(
                &folder,
                undo.as_deref(),
                baobab,
                has_files,
                needs_admin,
                self.focused_admin(window),
                self.show_hidden(),
            )
        };
        if let Some(ui) = self.window(window) {
            // The anchor is the whole grid scroller: point at the click, or
            // the popover lands at the scroller's edge, outside the window
            // (Claude's P2k review).
            dialogs::show_menu(&ui, "empty-space menu", anchor, &items, Some(at));
        }
    }

    pub fn fileop_started(&self, window: WindowId, id: u64) {
        crate::agent::job_started(self, id);
        if let Some(ui) = self.window(window) {
            ui.fileop_started();
            ui.trash_job_started();
        }
    }

    pub fn fileop_progress(&self, window: WindowId, id: u64, view: Option<ProgressView>) {
        crate::agent::job_started(self, id);
        if let Some(ui) = self.window(window) {
            ui.fileop_progress(view.clone());
            ui.trash_progress(view);
        }
    }

    pub fn fileop_dry_run(&self, window: WindowId, id: u64, request: &Request, lines: &[String]) {
        crate::agent::job_dry_run(self, id, lines.to_vec());
        crate::log!("fileops", "dry run: {}", lines.join(" | "));
        if let Some(ui) = self.window(window) {
            ui.fileop_progress(None);
            ui.trash_dry_run(request, lines);
        }
    }

    /// A revoked agent job never reached execution. The socket result is
    /// terminal, while the UI simply stops showing a job it must not run.
    pub fn fileop_revoked(&self, window: WindowId, id: u64, request: &Request, message: &str) {
        crate::agent::job_revoked(self, id, message.to_string());
        crate::log!("fileops", "job {id} revoked before execution: {message}");
        if let Some(ui) = self.window(window) {
            ui.fileop_progress(None);
            ui.trash_progress(None);
            let _ = request;
        }
    }

    pub fn fileop_empty_confirmation(&self, window: WindowId, id: u64, plan: Plan) {
        crate::agent::job_waiting(self, id);
        if let Some(ui) = self.window(window)
            && ui.trash_visible()
        {
            ui.confirm_empty_trash(id, &plan);
        } else if let Some(fileops) = self.fileops() {
            crate::log!(
                "fileops",
                "no visible Trash page for the permanent-delete confirmation; cancelling job {id}"
            );
            fileops.cancel_job(id);
        }
    }

    pub fn fileop_finished(
        &self,
        window: WindowId,
        id: u64,
        request: &Request,
        plan: &Plan,
        report: &Report,
    ) {
        // A known file operation can change any ancestor's total. Invalidate
        // conservatively; the next hover recalculates on demand.
        crate::folder::size::invalidate_all();
        let summary = if *request == Request::Undo {
            progress::undo_status(plan, report)
        } else {
            progress::summary(request, report)
        };
        *self.last_job_summary.borrow_mut() = Some(summary.clone());
        if plan.is_admin() {
            crate::log!(
                "admin",
                "{}: {} item(s), {} done",
                request.summary(),
                plan.steps().len(),
                report
                    .items
                    .iter()
                    .filter(|item| item.outcome == fm_core::fileops::ItemOutcome::Done)
                    .count()
            );
            // GVfs's admin backend reports renames in a form GtkDirectoryList
            // drops, which once left a deleted name listed beside its new one.
            // Re-read every administrator view rather than trust its monitor.
            let reloaded: usize = self
                .windows
                .borrow()
                .values()
                .map(|ui| ui.reload_admin_folders())
                .sum();
            crate::log!(
                "admin",
                "re-read {reloaded} administrator view(s) after the job"
            );
        }
        let failures = progress::failure_lines(report);
        crate::agent::job_finished(
            self,
            id,
            summary.clone(),
            report.lines(),
            failures.clone(),
            report.cancelled,
        );
        let details = (!failures.is_empty()).then(|| failures.join("\n"));
        crate::log!("fileops", "summary: {summary}");
        for line in report.lines() {
            crate::log!("fileops", "item: {line}");
        }
        if let Some(ui) = self.window(window) {
            ui.show_summary(&summary, details.clone());
            ui.trash_job_finished(request, &summary, details);
        }
    }

    /// The read-only copy of an archive entry is ready: launch it with the
    /// default app, the chosen app, or the Open With submenu.
    pub fn archive_opened(&self, window: WindowId, request: &Request, copy: &Path) {
        let Request::OpenArchiveEntry { app, chooser, .. } = request else {
            return;
        };
        let Some(ui) = self.window(window) else {
            return;
        };
        if *chooser {
            let anchor = ui.window().clone().upcast::<gtk::Widget>();
            openwith::show_submenu(&ui, &anchor, vec![copy.to_path_buf()]);
            return;
        }
        let result = match app {
            Some(app_id) => openwith::launch_with(&ui, app_id, &[copy.to_path_buf()]),
            None => self.launch_file(copy),
        };
        if let Err(error) = result {
            ui.show_summary(&error, None);
        }
    }

    pub fn fileop_refused(&self, window: WindowId, id: u64, request: &Request, message: &str) {
        crate::agent::job_failed(self, id, message.to_string());
        crate::log!("fileops", "refused: {message}");
        if let Some(ui) = self.window(window) {
            if matches!(request, Request::Undo) && message.contains("nothing to undo") {
                ui.show_nothing_to_undo();
            } else if matches!(
                request,
                Request::OpenArchiveEntry { .. } | Request::ExportArchiveEntries { .. }
            ) {
                // A1's sentence is the whole answer for a refused entry.
                ui.show_summary(message, None);
            } else {
                ui.show_summary(&format!("{}: {message}", request.summary()), None);
            }
            ui.trash_refused(request, message);
        }
    }

    pub fn fileop_clear_clipboard(&self, window: WindowId) {
        if let Some(ui) = self.window(window) {
            clipboard::clear(&ui.display());
            crate::log!("fileops", "cleared the clipboard after a cut paste");
        }
    }

    pub fn fileop_conflicts(
        &self,
        window: WindowId,
        id: u64,
        flow: fileops::conflict::ConflictFlow,
        done: Box<dyn Fn(Decisions)>,
    ) {
        crate::agent::job_waiting(self, id);
        if let Some(ui) = self.window(window) {
            dialogs::show_conflicts(&ui, flow, Rc::from(done));
        }
    }

    /// Not enough space on the target drive for a copy or move (P2bl).
    pub fn fileop_space_short(
        &self,
        window: WindowId,
        id: u64,
        short: &fm_core::fileops::space::SpaceShort,
        verb: &str,
        done: Rc<dyn Fn(dialogs::SpaceAnswer)>,
    ) {
        crate::agent::job_waiting(self, id);
        match self.window(window) {
            Some(ui) => dialogs::ask_space(&ui, short, verb, done),
            None => done(dialogs::SpaceAnswer::Cancel),
        }
    }

    /// P2bs: a job that didn't start because of files the user can't read
    /// or remove. Ask what to do; every way on is a new job or a command.
    pub fn fileop_access_blocked(
        self: &Rc<Self>,
        window: WindowId,
        id: u64,
        blocked: fm_core::fileops::access::Blocked,
    ) {
        crate::agent::job_waiting(self, id);
        let Some(ui) = self.window(window) else {
            return;
        };
        let weak = Rc::downgrade(self);
        let blocked = Rc::new(blocked);
        let answer_blocked = blocked.clone();
        dialogs::ask_access(
            &ui,
            &blocked,
            Rc::new(move |answer| {
                if let Some(process) = weak.upgrade() {
                    process.answer_access(window, &answer_blocked, answer);
                }
            }),
        );
    }

    fn answer_access(
        self: &Rc<Self>,
        window: WindowId,
        blocked: &Rc<fm_core::fileops::access::Blocked>,
        answer: dialogs::AccessAnswer,
    ) {
        use fm_core::admin::Scope;
        use fm_core::fileops::access::Choice;
        crate::log!("fileops", "blocked job: {answer:?}");
        let Some(fileops) = self.fileops() else {
            return;
        };
        let all = dialogs::request_paths(&blocked.request);
        let blocked_paths = blocked.blocked_paths();
        let destination = match &blocked.request {
            Request::Copy { to, .. } | Request::Move { to, .. } => Some(to.clone()),
            _ => None,
        };
        let choice = match answer {
            dialogs::AccessAnswer::Cancel => {
                if let Some(ui) = self.window(window) {
                    ui.show_summary("Nothing was changed", None);
                }
                return;
            }
            dialogs::AccessAnswer::ShowFile => {
                if let Some(path) = blocked.first_path()
                    && let (Some(folder), Some(name)) = (path.parent(), path.file_name())
                {
                    self.nav_go_select(window, folder.to_path_buf(), &[name.to_os_string()]);
                }
                return;
            }
            dialogs::AccessAnswer::Choice(choice) => choice,
        };
        match choice {
            Choice::SkipThose => {
                fileops.submit(
                    window,
                    with_request_paths(&blocked.request, blocked.clean.clone()),
                    false,
                    None,
                );
            }
            Choice::LetMeOpen => {
                fileops.submit_then(
                    window,
                    Request::TakeOwnership {
                        paths: blocked_paths,
                        scope: Scope::User,
                    },
                    blocked.request.clone(),
                );
            }
            Choice::CopyInstead => {
                if let Some(to) = destination {
                    fileops.submit(
                        window,
                        Request::Copy {
                            paths: all,
                            to,
                            scope: Scope::User,
                            target_scope: Scope::User,
                            helper: false,
                        },
                        false,
                        None,
                    );
                }
            }
            Choice::MakeMine | Choice::CopyAsAdmin | Choice::DeleteAsAdmin => {
                let Some(ui) = self.window(window) else {
                    return;
                };
                let me = fm_core::admin::current_uid()
                    .map(fm_core::fileops::access::owner_words)
                    .unwrap_or_else(|_| "you".to_string());
                let Some(text) = dialogs::confirm_text(
                    choice,
                    blocked,
                    &me,
                    &fm_core::fileops::access::owner_words,
                ) else {
                    return;
                };
                let weak = Rc::downgrade(self);
                let blocked = blocked.clone();
                dialogs::confirm_access(
                    &ui,
                    text,
                    choice == Choice::DeleteAsAdmin,
                    Rc::new(move |go| {
                        let Some(process) = weak.upgrade() else {
                            return;
                        };
                        if !go {
                            if let Some(ui) = process.window(window) {
                                ui.show_summary("Nothing was changed", None);
                            }
                            return;
                        }
                        process.run_access_choice(window, &blocked, choice);
                    }),
                );
            }
        }
    }

    /// The confirmed administrator choices, as their UI-only commands.
    fn run_access_choice(
        self: &Rc<Self>,
        window: WindowId,
        blocked: &fm_core::fileops::access::Blocked,
        choice: fm_core::fileops::access::Choice,
    ) {
        use fm_core::fileops::access::Choice;
        let all = dialogs::request_paths(&blocked.request);
        let invocation = match (choice, &blocked.request) {
            (Choice::DeleteAsAdmin, _) => {
                Invocation::with_paths("file.delete-as-admin", path_args(&all))
            }
            (Choice::CopyAsAdmin, Request::Copy { to, .. }) => {
                let mut arguments = path_args(&all);
                arguments.push(path_arg("to", to));
                Invocation::with_paths("file.copy-as-admin", arguments)
            }
            (Choice::MakeMine, request) => {
                // The items without a problem go now, as asked; the others
                // after they are the user's.
                if !blocked.clean.is_empty()
                    && let Some(fileops) = self.fileops()
                {
                    fileops.submit(
                        window,
                        with_request_paths(request, blocked.clean.clone()),
                        false,
                        None,
                    );
                }
                let mut arguments = path_args(&blocked.blocked_paths());
                match request {
                    Request::Move { to, .. } => {
                        arguments.push(("then".to_string(), "move".into()));
                        arguments.push(path_arg("to", to));
                    }
                    _ => arguments.push(("then".to_string(), "trash".into())),
                }
                Invocation::with_paths("file.take-ownership", arguments)
            }
            _ => return,
        };
        self.dispatch_for_window(window, Caller::Ui, invocation);
    }

    /// Open the Trash page in a window.
    pub fn open_trash(&self, window: WindowId) {
        if let Some(ui) = self.window(window) {
            ui.dispatch(Caller::Ui, Invocation::new("trash.open", Vec::new()));
        }
    }

    /// No room in the Trash on the main drive for a delete (P2bm): ask, and
    /// call `done(true)` only after Delete Permanently and Delete.
    pub fn fileop_no_room(
        &self,
        window: WindowId,
        id: u64,
        room: &fm_core::fileops::TrashRoom,
        done: Rc<dyn Fn(bool)>,
    ) {
        crate::agent::job_waiting(self, id);
        let names: Vec<String> = room
            .paths
            .iter()
            .filter_map(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        match self.window(window) {
            Some(ui) => dialogs::confirm_no_room(&ui, &names, room.needed, room.free, done),
            None => done(false),
        }
    }

    /// Gimbal Manager M50 G / M52: `gimbal-manager --install-folder PATH` for
    /// a folder, or `gimbal-manager PATH` for a tar archive file.
    fn launch_install_with_manager(&self, path: &Path) -> Result<(), String> {
        let Some(executable) =
            menus::find_on_path("gimbal-manager", std::env::var_os("PATH").as_deref())
        else {
            return Err("Gimbal Manager is not on PATH".to_string());
        };
        let mut cmd = std::process::Command::new(executable);
        if path.is_dir() {
            cmd.arg("--install-folder");
        }
        cmd.arg(path);
        match cmd.spawn() {
            Ok(_) => {
                crate::log!("install", "sent {} to Gimbal Manager", path.display());
                Ok(())
            }
            Err(error) => Err(format!(
                "could not open Gimbal Manager for {}: {error}",
                path.display()
            )),
        }
    }

    fn launch_disk_usage(&self, path: &Path) -> Result<(), String> {
        let Some(executable) = menus::find_on_path("baobab", std::env::var_os("PATH").as_deref())
        else {
            return Err("the disk-usage analyser (baobab) is not on PATH".to_string());
        };
        match std::process::Command::new(executable).arg(path).spawn() {
            Ok(_) => {
                crate::log!("disk-usage", "launched baobab for {}", path.display());
                Ok(())
            }
            Err(error) => {
                let message = format!("could not launch baobab for {}: {error}", path.display());
                crate::log!("disk-usage", "{message}");
                Err(message)
            }
        }
    }

    pub fn schedule_save(self: &Rc<Self>) {
        if self.headless || self.portal {
            return;
        }
        let now = crate::save::now_ms();
        let mut debounce = self.debounce.get();
        debounce.change(now);
        self.debounce.set(debounce);
        if let Some(source) = self.save_source.borrow_mut().take() {
            source.remove();
        }
        let remaining = debounce.remaining(now).max(1);
        let weak = Rc::downgrade(self);
        let source =
            glib::timeout_add_local_once(std::time::Duration::from_millis(remaining), move || {
                if let Some(process) = weak.upgrade() {
                    process.save_source.borrow_mut().take();
                    process.save_now(false);
                }
            });
        *self.save_source.borrow_mut() = Some(source);
    }

    pub fn save_now(self: &Rc<Self>, blocking: bool) {
        if let Some(source) = self.save_source.borrow_mut().take() {
            source.remove();
        }
        self.debounce.set(Debounce::new(SAVE_DELAY_MS));
        let Some(path) = self.session_path.clone() else {
            crate::log!("session", "no session path; the workspace is not saved");
            return;
        };
        let preserve_bad = self.preserve_bad.replace(false);
        let workspace = self.workspace.borrow().clone();
        // A blocking save is also the quit barrier: even an empty workspace
        // sends a task so the writer drains earlier queued saves before the
        // process ends. A normal empty save stays a no-op.
        if workspace.windows.is_empty() && !preserve_bad && !blocking {
            return;
        }
        if blocking {
            self.saver.save_now(path, workspace, preserve_bad);
        } else {
            self.saver.save(path, workspace, preserve_bad);
        }
    }

    /// A hotkey in this window is ignored while one of its dialogs is up.
    pub fn hotkeys_blocked(&self, window: WindowId) -> bool {
        self.window(window)
            .is_some_and(|ui| ui.header().dialogs_open())
    }
}

/// A window needs a human answer when a dialog owns it, or when the preview
/// has unsaved edits or an active save. The preview close bypass flag is not a
/// prompt predicate: it starts false in every clean window.
pub fn prompt_pending(
    windows: impl IntoIterator<Item = (bool, Option<fm_core::preview::EditorActivity>)>,
) -> bool {
    windows.into_iter().any(|(dialog, activity)| {
        dialog || activity.is_some_and(|activity| activity.dirty || activity.saving)
    })
}

/// The direction in a `split.move-tile-*` or `split.focus-*` name.
fn split_direction(name: &str) -> fm_core::workspace::FocusDir {
    use fm_core::workspace::FocusDir;
    if name.ends_with("-left") {
        FocusDir::Left
    } else if name.ends_with("-right") {
        FocusDir::Right
    } else if name.ends_with("-up") {
        FocusDir::Up
    } else {
        FocusDir::Down
    }
}

/// A command that needs a selection and found none.
const NOTHING_SELECTED: &str = "nothing is selected";

/// Why a command did nothing, as the status line says it, or `None` when it
/// did something.
fn refusal_words(outcome: &Outcome) -> Option<String> {
    let why = match outcome {
        Outcome::Error(error) => error.to_string(),
        Outcome::Failed(message) => message.trim_start_matches("refused: ").to_string(),
        Outcome::Done | Outcome::DryRun(_) => return None,
    };
    let mut letters = why.chars();
    let first = letters.next()?;
    Some(first.to_uppercase().chain(letters).collect())
}

fn log_outcome(invocation: &Invocation, outcome: &Outcome) {
    match outcome {
        Outcome::Error(error) => crate::log!("command", "{error}"),
        Outcome::Failed(message) => {
            crate::log!("command", "{}: {message}", invocation.name());
        }
        Outcome::DryRun(lines) => crate::log!(
            "command",
            "{} dry run: {} lines",
            invocation.name(),
            lines.len()
        ),
        Outcome::Done => {}
    }
}

/// The commands a picker window answers (P2am F1, extended by P2an F2 and
/// P2at F3): navigation, selection, the two sort commands and the hidden-files
/// switch, the dialog's own two answers, `search.open`, and — for Save only —
/// `file.new-folder`. The catalogue's picker names are included from the one
/// list, so the window and the caller rules cannot drift apart. `search.open`
/// is `Effect::View`: it reads the model's folder, hands a query to the
/// read-only worker and shows the results page, and writes no config, no
/// session and no file. `file.new-folder` is the one file-changing command the
/// picker may run: New Folder creates exactly the folder the user asked for and
/// nothing else, and it is never bound to a key.
pub(crate) fn picker_accepts(name: &str) -> bool {
    fm_core::command::PICKER_COMMANDS.contains(&name)
        || matches!(
            name,
            "nav.go"
                | "nav.back"
                | "nav.forward"
                | "nav.up"
                | "nav.refresh"
                | "nav.focus-path"
                | "search.open"
                | "selection.all"
                | "selection.none"
                | "view.set-sort"
                | "view.clear-folder-sort"
                | "view.set-hidden"
                | "view.toggle-hidden"
                | "file.new-folder"
        )
}

/// The refusal a picker gives any other command, before any handler runs.
pub(crate) fn picker_refusal(name: &str) -> Option<String> {
    if picker_accepts(name) {
        None
    } else {
        Some(format!("{name} is not available in the file chooser"))
    }
}

/// The desktop entry fields that decide an application's administrator URL.
struct DesktopEntryFields {
    categories: Option<String>,
    exec: Option<String>,
    flatpak: bool,
    snap: bool,
}

/// The default application's `Categories`, `Exec`, `X-Flatpak` and
/// `X-SnapInstanceName` fields. GLib 2.88 moved `GDesktopAppInfo` into its
/// GioUnix namespace, which gio 0.22.10 does not expose, so this reads the
/// entry named by `AppInfo::id` through the data directories. `commandline`
/// remains the fallback for an entry that was not found.
fn desktop_entry_fields(app: &gio::AppInfo) -> DesktopEntryFields {
    let id = app.id().map(|id| id.to_string());
    let mut key_file = None;
    if let Some(id) = &id {
        let mut directories = vec![glib::user_data_dir().join("applications")];
        directories.extend(
            glib::system_data_dirs()
                .into_iter()
                .map(|directory| directory.join("applications")),
        );
        // Flatpak and Snap export their own desktop entries. They are usually
        // on XDG_DATA_DIRS too, but not in every session.
        for directory in [
            glib::user_data_dir().join("flatpak/exports/share/applications"),
            PathBuf::from("/var/lib/flatpak/exports/share/applications"),
            PathBuf::from("/var/lib/snapd/desktop/applications"),
        ] {
            if !directories.contains(&directory) {
                directories.push(directory);
            }
        }
        let file = glib::KeyFile::new();
        if file
            .load_from_dirs(Path::new(id), &directories, glib::KeyFileFlags::NONE)
            .is_ok()
        {
            key_file = Some(file);
        }
    }

    let value = |key: &str| {
        key_file
            .as_ref()
            .and_then(|file| file.value("Desktop Entry", key).ok())
            .map(|value| value.to_string())
    };
    let has = |key: &str| {
        key_file
            .as_ref()
            .and_then(|file| file.has_key("Desktop Entry", key).ok())
            .unwrap_or(false)
    };
    let exec = value("Exec").or_else(|| {
        app.commandline()
            .map(|command| command.to_string_lossy().into_owned())
    });

    DesktopEntryFields {
        categories: value("Categories"),
        exec,
        flatpak: has("X-Flatpak"),
        snap: has("X-SnapInstanceName"),
    }
}

/// What this user may do with a paste source, from GIO's own access check
/// (`access::can-read`, `access::can-delete`). `None` when the file can't be
/// queried at all, as inside a folder only root can enter.
fn source_access(path: &Path) -> fm_core::admin::SourceAccess {
    let info = gio::File::for_path(path)
        .query_info(
            "access::can-read,access::can-delete",
            gio::FileQueryInfoFlags::NONE,
            None::<&gio::Cancellable>,
        )
        .ok()?;
    Some((
        info.boolean("access::can-read"),
        info.boolean("access::can-delete"),
    ))
}

fn kio_admin_installed() -> bool {
    Path::new("/usr/share/polkit-1/actions/org.kde.kio.admin.policy").is_file()
}

/// P2bs: the same request over other paths (Skip Those, Make Mine's items
/// without a problem).
fn with_request_paths(request: &Request, paths: Vec<PathBuf>) -> Request {
    let mut request = request.clone();
    match &mut request {
        Request::Trash { paths: old, .. }
        | Request::Copy { paths: old, .. }
        | Request::Move { paths: old, .. }
        | Request::DeletePermanent { paths: old, .. } => *old = paths,
        _ => {}
    }
    request
}

fn argument_path(command: &CheckedCommand, name: &str) -> Option<PathBuf> {
    match command.get(name) {
        Some(Value::Path(path)) => Some(path.clone()),
        _ => None,
    }
}

/// A session tab's folder may be an archive through-path. It is not a real
/// directory, but it can still be restored; a damaged or missing archive
/// falls through and takes the ordinary missing-folder fallback.
fn session_location_exists(path: &Path) -> bool {
    path.is_dir() || fm_core::archive::locate(path).is_some()
}

/// `file.open` enters an archive only in an ordinary window. An administrator
/// tab launches it with its default app (A1 reads with `std::fs`, not through
/// `admin://`), and the picker returns archives as files.
///
/// P2bq: a zip-based document (`.docx`, `.epub`, …) is not entered; it
/// launches its app. Its menu's Browse Contents enters it on purpose.
fn may_enter_archive(admin: bool, portal: bool, path: &Path) -> bool {
    !admin && !portal && fm_core::archive::opens_as_folder(path)
}

fn argument_paths(command: &CheckedCommand, name: &str) -> Option<Vec<PathBuf>> {
    match command.get(name) {
        Some(Value::Paths(paths)) => Some(paths.clone()),
        _ => None,
    }
}

fn mounted_roots(volumes: &crate::volumes::Volumes) -> HashSet<PathBuf> {
    volumes
        .entries()
        .iter()
        .filter_map(|entry| entry.state().root().map(Path::to_path_buf))
        .filter(|root| root != Path::new("/"))
        .collect()
}

fn argument_text(command: &CheckedCommand, name: &str) -> Option<String> {
    match command.get(name) {
        Some(Value::Text(text)) => Some(text.clone()),
        Some(Value::Choice(choice)) => Some((*choice).to_string()),
        _ => None,
    }
}

fn argument_index(command: &CheckedCommand, name: &str) -> Option<usize> {
    match command.get(name) {
        Some(Value::Int(value)) => usize::try_from(*value).ok(),
        _ => None,
    }
}

/// This process's user id: the owner of `/proc/self` (no libc call, as
/// fm-core's `current_uid`).
fn process_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|metadata| metadata.uid())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::{CloseGuard, close_guard_decision};
    use fm_core::preview::{
        EditorActivity, EditorIdentity, FileRevision, LineEnding, Loaded, PreviewContent,
        PreviewDocument, PreviewSession, SaveCompletion, Selection, TextDocument, TextEncoding,
        WriteAccess,
    };
    use std::sync::Arc;

    fn revision() -> FileRevision {
        FileRevision {
            device: 1,
            inode: 2,
            size: 3,
            modified_sec: 4,
            modified_nsec: 0,
            changed_sec: 4,
            changed_nsec: 0,
            etag: None,
        }
    }

    #[test]
    fn an_archive_is_entered_only_in_an_ordinary_window() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch =
            std::env::temp_dir().join(format!("gimbal-p2bd-open-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("a.txt"), b"a").unwrap();
        let zip = scratch.join("a.zip");
        fm_core::archive::create(
            fm_core::archive::ArchiveKind::Zip,
            &[scratch.join("a.txt")],
            &scratch,
            &zip,
            fm_core::archive::CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        assert!(may_enter_archive(false, false, &zip));
        assert!(
            !may_enter_archive(true, false, &zip),
            "an administrator tab opens the archive with its app"
        );
        assert!(
            !may_enter_archive(false, true, &zip),
            "the picker returns archives as files"
        );

        let rar = scratch.join("a.rar");
        std::fs::write(&rar, b"Rar!\x1a\x07\x00").unwrap();
        assert!(!may_enter_archive(false, false, &rar));
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn activity(editor: u64, buffer: u64, dirty: bool, saving: bool) -> EditorActivity {
        EditorActivity {
            identity: EditorIdentity {
                editor_id: editor,
                path: PathBuf::from("/tmp/a.txt"),
                revision: revision(),
                buffer_revision: buffer,
            },
            dirty,
            saving,
        }
    }

    fn chooser_parts(disk_installed: bool, chain: &[&str], pending_restart: bool) -> ChooserParts {
        ChooserParts {
            disk_installed,
            chain: chain.iter().map(|name| name.to_string()).collect(),
            available: vec![
                fm_core::portals_conf::GIMBAL.to_string(),
                fm_core::portals_conf::GTK.to_string(),
            ],
            pending_restart,
        }
    }

    /// The asynchronous Open and Save dialogs check fills in the same text
    /// the synchronous one did, for every `Health` state, with the bus's
    /// answer injected (P2aw).
    #[test]
    fn the_bus_answer_fills_in_the_same_health_text_for_every_state() {
        let bus_answer = |answer: bool| -> Vec<String> {
            if answer {
                vec![GIMBAL_PORTAL_BUS_NAME.to_string()]
            } else {
                Vec::new()
            }
        };
        let health = |parts: &ChooserParts, answer: &Vec<String>| {
            file_chooser_health_with(parts, parts.disk_installed && bus_list_has_gimbal(answer))
        };

        // Files installed, bus lists Gimbal: Gimbal handles the dialogs.
        let parts = chooser_parts(true, &[fm_core::portals_conf::GIMBAL], false);
        assert_eq!(
            health(&parts, &bus_answer(true)),
            portals_conf::Health::Gimbal
        );
        assert_eq!(
            portals_conf::status_text(&health(&parts, &bus_answer(true))),
            "Open and Save dialogs: Gimbal"
        );

        // Files installed, bus does not list Gimbal: not installed, exactly
        // what the synchronous path said when the bus kept the name off.
        assert_eq!(
            health(&parts, &bus_answer(false)),
            portals_conf::Health::NotInstalled
        );
        assert_eq!(
            portals_conf::status_text(&health(&parts, &bus_answer(false))),
            "Not installed: the portal backend files are missing"
        );

        // Files missing: no bus answer can install them.
        let parts = chooser_parts(false, &[fm_core::portals_conf::GIMBAL], false);
        assert_eq!(
            health(&parts, &bus_answer(true)),
            portals_conf::Health::NotInstalled
        );

        // Another backend first in the chain.
        let parts = chooser_parts(true, &[fm_core::portals_conf::GTK], false);
        assert_eq!(
            health(&parts, &bus_answer(true)),
            portals_conf::Health::Backend(fm_core::portals_conf::GTK.to_string())
        );
        assert_eq!(
            portals_conf::status_text(&health(&parts, &bus_answer(true))),
            "Open and Save dialogs: GTK"
        );

        // The chain names no backend: none.
        let parts = chooser_parts(true, &["none"], false);
        assert_eq!(
            health(&parts, &bus_answer(true)),
            portals_conf::Health::None
        );
        assert_eq!(
            portals_conf::status_text(&health(&parts, &bus_answer(true))),
            "Open and Save dialogs: none"
        );

        // A pending restart reports the saved state, enabled or not.
        let parts = chooser_parts(true, &[fm_core::portals_conf::GIMBAL], true);
        assert_eq!(
            health(&parts, &bus_answer(true)),
            portals_conf::Health::PendingRestart { enabled: true }
        );
        let parts = chooser_parts(true, &[fm_core::portals_conf::GTK], true);
        assert_eq!(
            health(&parts, &bus_answer(true)),
            portals_conf::Health::PendingRestart { enabled: false }
        );
        assert_eq!(
            portals_conf::status_text(&health(&parts, &bus_answer(true))),
            "Saved; sign out and back in to apply"
        );

        // The bus's answer only counts when it is Gimbal's backend name.
        assert!(bus_list_has_gimbal(&[GIMBAL_PORTAL_BUS_NAME.to_string()]));
        assert!(bus_list_has_gimbal(&[
            "org.freedesktop.impl.portal.gtk".to_string(),
            GIMBAL_PORTAL_BUS_NAME.to_string(),
        ]));
        assert!(!bus_list_has_gimbal(&[
            "org.freedesktop.impl.portal.gtk".to_string(),
            "org.freedesktop.impl.portal.kde".to_string(),
        ]));
        assert!(!bus_list_has_gimbal(&[]));
    }

    #[test]
    fn clean_close_and_quit_need_no_human_prompt() {
        assert!(!prompt_pending([]));
        assert!(!prompt_pending([(false, None)]));
        assert!(!prompt_pending([(
            false,
            Some(activity(1, 2, false, false))
        )]));
    }

    #[test]
    fn dirty_or_saving_or_dialog_windows_block_close_and_quit() {
        assert!(prompt_pending([(false, Some(activity(1, 2, true, false)))]));
        assert!(prompt_pending([(false, Some(activity(1, 2, false, true)))]));
        assert!(prompt_pending([(true, None)]));
        assert!(!prompt_pending([
            (false, Some(activity(1, 2, false, false))),
            (false, None),
        ]));
    }

    fn window(number: u64) -> WindowId {
        WindowId::from_raw(number)
    }

    #[test]
    fn a_portal_process_has_no_session_and_schedules_no_save() {
        let base = std::env::temp_dir().join(format!(
            "gimbal-portal-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let home = base.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let config = base.join("config.toml");
        let session = base.join("session.toml");

        let process = Process::headless_portal(config.clone(), home.clone(), None);
        assert!(process.is_portal());
        assert!(
            process.session_path.is_none(),
            "the picker must have no session file"
        );
        process.schedule_save();
        process.save_now(false);
        assert!(!session.exists());

        // Defence in depth: even handed a path, the portal never schedules a
        // write, so a future constructor cannot start saving the picker.
        let guarded = Process::headless_portal(config, home, Some(session.clone()));
        guarded.schedule_save();
        assert!(!session.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    fn prompt(window: WindowId) -> QuitStep {
        QuitStep::Prompt { window }
    }

    fn preview_document(path: &str, text: &str) -> PreviewDocument {
        PreviewDocument {
            path: PathBuf::from(path),
            name: Path::new(path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            size: text.len() as u64,
            revision: revision(),
            access: WriteAccess {
                file_writable: true,
                parent_writable: true,
                reason: None,
            },
            content: PreviewContent::Text(TextDocument {
                text: text.to_string(),
                encoding: TextEncoding {
                    bom: false,
                    line_ending: Some(LineEnding::Lf),
                },
            }),
        }
    }

    fn dirty_preview(path: &str) -> PreviewSession {
        let mut session = PreviewSession::new();
        let ticket = session.select(Selection::file(path)).unwrap();
        session.load_finished(&ticket, Loaded::Document(preview_document(path, "A")));
        session.begin_edit(0).unwrap();
        session.mark_dirty(1);
        session
    }

    #[test]
    fn quit_rechecks_a_clean_window_dirtied_during_another_prompt() {
        let (a, b) = (window(1), window(2));
        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, None), (b, None)]),
            QuitStep::Finish
        );
        quit.cancel(request);

        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(
                request,
                &[(a, Some(activity(1, 1, true, false))), (b, None)]
            ),
            prompt(a)
        );
        // B was clean when the request started and is dirty by the time A's
        // question is answered.
        assert_eq!(
            quit.next(
                request,
                &[(a, None), (b, Some(activity(2, 1, true, false)))]
            ),
            prompt(b)
        );
        assert_eq!(
            quit.next(request, &[(a, None), (b, None)]),
            QuitStep::Finish
        );
        quit.cancel(request);
    }

    #[test]
    fn a_handled_window_edited_again_is_asked_again() {
        let a = window(1);
        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, false)))]),
            prompt(a)
        );
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 2, true, false)))]),
            prompt(a)
        );
        assert_eq!(quit.next(request, &[(a, None)]), QuitStep::Finish);
        quit.cancel(request);
    }

    #[test]
    fn a_newly_created_dirty_window_joins_a_pending_quit() {
        let (a, c) = (window(1), window(3));
        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, false)))]),
            prompt(a)
        );
        assert_eq!(
            quit.next(
                request,
                &[
                    (a, Some(activity(1, 1, true, false))),
                    (c, Some(activity(3, 1, true, false))),
                ]
            ),
            prompt(c)
        );
        quit.cancel(request);
    }

    #[test]
    fn repeated_quit_and_cancel_are_scoped_to_one_request() {
        let a = window(1);
        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert!(
            quit.begin().is_none(),
            "a second Quit must not start a dialog"
        );
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, false)))]),
            prompt(a)
        );
        quit.cancel(request);
        assert!(!quit.is_active(request));
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, false)))]),
            QuitStep::Inactive
        );
        let later = quit.begin().expect("a later Quit starts fresh");
        assert_ne!(later, request);
        quit.cancel(later);
    }

    #[test]
    fn final_quit_requires_no_dirty_or_saving_window() {
        let a = window(1);
        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, false)))]),
            prompt(a)
        );
        // Handled but still dirty: never finish silently.
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, false)))]),
            prompt(a)
        );
        // An active save is prompted so the continuation binds to that job.
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, true)))]),
            prompt(a)
        );
        // A clean editor is not a prompt.
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, false, false)))]),
            QuitStep::Finish
        );
        quit.cancel(request);
    }

    #[test]
    fn a_save_failure_cancels_the_whole_pending_quit() {
        let (a, b) = (window(1), window(2));
        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, Some(activity(1, 1, true, false)))]),
            prompt(a)
        );
        // The panel calls the cancel closure when its save fails.
        quit.cancel(request);
        assert_eq!(
            quit.next(
                request,
                &[
                    (a, Some(activity(1, 1, true, false))),
                    (b, Some(activity(2, 1, true, false))),
                ]
            ),
            QuitStep::Inactive,
            "a cancelled request does not keep prompting"
        );
    }

    #[test]
    fn a_quit_does_not_take_over_an_existing_window_close_request() {
        let (a, b) = (window(1), window(2));
        let session = RefCell::new(dirty_preview("/tmp/a.txt"));
        assert_eq!(
            close_guard_decision(&session, false),
            CloseGuard::Waiting,
            "A's ordinary window close owns the panel"
        );

        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, session.borrow().activity()), (b, None)]),
            prompt(a)
        );
        // Quit reaches A, but must not overwrite A's dialog or continuation.
        assert_eq!(close_guard_decision(&session, false), CloseGuard::Busy);
        quit.cancel(request);
        assert!(!quit.is_active(request));
        assert!(
            session.borrow().has_close(),
            "A's close request must remain intact"
        );
        assert!(session.borrow().is_dirty());
    }

    #[test]
    fn quit_works_again_after_an_existing_close_is_cancelled() {
        let (a, b) = (window(1), window(2));
        let session = RefCell::new(dirty_preview("/tmp/a.txt"));
        assert_eq!(close_guard_decision(&session, false), CloseGuard::Waiting);
        session.borrow_mut().invalidate_close();

        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, session.borrow().activity()), (b, None)]),
            prompt(a)
        );
        assert_eq!(
            close_guard_decision(&session, false),
            CloseGuard::Waiting,
            "Quit may arm its own dialog once A's close is cancelled"
        );
        quit.cancel(request);
    }

    #[test]
    fn quit_works_again_after_an_existing_close_is_saved() {
        let (a, b) = (window(1), window(2));
        let session = RefCell::new(dirty_preview("/tmp/a.txt"));
        assert_eq!(close_guard_decision(&session, false), CloseGuard::Waiting);
        let save = session.borrow_mut().begin_save_original().unwrap();
        session.borrow_mut().bind_close_to_save(&save);
        assert_eq!(
            session
                .borrow_mut()
                .save_finished(&save, preview_document("/tmp/a.txt", "saved")),
            SaveCompletion::Applied
        );
        assert!(session.borrow().has_close());
        assert!(session.borrow_mut().take_close().is_some());

        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, None), (b, None)]),
            QuitStep::Finish
        );
        quit.cancel(request);
    }

    #[test]
    fn quit_works_again_after_an_existing_close_is_discarded() {
        let (a, b) = (window(1), window(2));
        let session = RefCell::new(dirty_preview("/tmp/a.txt"));
        assert_eq!(close_guard_decision(&session, false), CloseGuard::Waiting);
        let close = session.borrow().close_request().cloned().unwrap();
        assert!(session.borrow_mut().discard_preserving_close().is_some());
        assert!(session.borrow().close_ready(&close));
        assert!(session.borrow_mut().take_close().is_some());

        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, None), (b, None)]),
            QuitStep::Finish
        );
        quit.cancel(request);
    }

    #[test]
    fn a_window_close_save_failure_clears_its_continuation_and_allows_a_new_quit() {
        let (a, b) = (window(1), window(2));
        let session = RefCell::new(dirty_preview("/tmp/a.txt"));
        assert_eq!(close_guard_decision(&session, false), CloseGuard::Waiting);
        let save = session.borrow_mut().begin_save_original().unwrap();
        session.borrow_mut().bind_close_to_save(&save);
        assert!(session.borrow_mut().save_failed(&save, "disk full"));
        assert!(!session.borrow().has_close());

        let mut quit = QuitCoordinator::default();
        let request = quit.begin().unwrap();
        assert_eq!(
            quit.next(request, &[(a, session.borrow().activity()), (b, None)]),
            prompt(a)
        );
        // A is still dirty, but its failed close no longer blocks a new Quit.
        assert_eq!(close_guard_decision(&session, false), CloseGuard::Waiting);
        quit.cancel(request);
    }

    #[test]
    fn stale_quit_continuations_cannot_finish_a_cancelled_or_new_request() {
        let a = window(1);
        let mut quit = QuitCoordinator::default();
        let first = quit.begin().unwrap();
        assert_eq!(
            quit.next(first, &[(a, Some(activity(1, 1, true, false)))]),
            prompt(a)
        );
        quit.cancel(first);
        assert_eq!(
            quit.next(first, &[(a, None)]),
            QuitStep::Inactive,
            "a cancelled request's continuation is a no-op"
        );

        let second = quit.begin().unwrap();
        assert_ne!(first, second);
        assert_eq!(
            quit.next(first, &[(a, None)]),
            QuitStep::Inactive,
            "the old request cannot finish the new one"
        );
        assert_eq!(quit.next(second, &[(a, None)]), QuitStep::Finish);
        quit.cancel(second);
    }

    // -----------------------------------------------------------------------
    // Search routing
    // -----------------------------------------------------------------------

    struct SearchScratch {
        root: PathBuf,
    }

    impl Drop for SearchScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    struct NoClipboard;

    impl crate::fileops::clipboard::Reader for NoClipboard {
        fn read(
            &self,
            _display: Option<&gtk::gdk::Display>,
            done: Box<dyn FnOnce(Result<crate::fileops::clipboard::ClipboardPayload, String>)>,
        ) {
            done(Err("the routing test has no clipboard".to_string()));
        }
    }

    fn search_scratch(tag: &str) -> SearchScratch {
        let root = PathBuf::from(format!(
            "/tmp/gimbal-search-ui-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).expect("scratch home");
        SearchScratch { root }
    }

    fn headless_search_process(scratch: &SearchScratch) -> Rc<Process> {
        // Each headless process owns its runtime. Production has one process
        // and therefore one runtime, but parallel tests must not compete for a
        // shared evidence result channel.
        headless_search_process_with(
            scratch,
            Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
                crate::search::SearchService::new(),
            ))),
        )
    }

    #[test]
    fn group_open_refuses_a_missing_folder_without_opening_anything() {
        let scratch = search_scratch("group-open");
        let process = headless_search_process(&scratch);
        let events = process
            .workspace
            .borrow_mut()
            .window_new(Some(scratch.root.join("home")))
            .expect("a scratch window");
        let window = events
            .iter()
            .find_map(|event| match event {
                Event::WindowOpened(id) => Some(*id),
                _ => None,
            })
            .expect("window id");
        let before = process.workspace.borrow().clone();
        let missing = scratch.root.join("missing");

        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new(
                "group.open",
                vec![
                    (
                        "paths".to_string(),
                        scratch.root.join("home").display().to_string(),
                    ),
                    ("paths".to_string(), missing.display().to_string()),
                ],
            ),
        );
        assert!(
            matches!(outcome, Outcome::Failed(ref message) if message.contains("missing")),
            "{outcome:?}"
        );
        assert_eq!(*process.workspace.borrow(), before);
    }

    /// A real GTK widget process for the entry-to-visible-results regression.
    /// It constructs the same window, header, content stack, list store and
    /// factory as production. The test owns the GLib context and never runs or
    /// registers the `GApplication`.
    fn gtk_search_process(
        scratch: &SearchScratch,
        application: &adw::Application,
        runtime: Rc<crate::search::SearchRuntime>,
    ) -> Rc<Process> {
        let path = scratch.root.join("config.toml");
        let (config_file, _problems) = ConfigFile::load(&path);
        let config = config_file.config().clone();
        let process = Rc::new(Process {
            application: Some(application.clone()),
            config: Rc::new(RefCell::new(config_file)),
            look: Some(Look::new(
                config.look.base * config.look.scale,
                config.look.opacity,
                Some(config.look.font.clone()).filter(|font| !font.is_empty()),
            )),
            workspace: RefCell::new(Workspace::with_home(scratch.root.join("home"))),
            windows: RefCell::new(BTreeMap::new()),
            folder_views: RefCell::new(Vec::new()),
            session_path: None,
            saver: Saver::new(),
            save_source: RefCell::new(None),
            debounce: Cell::new(Debounce::new(SAVE_DELAY_MS)),
            preserve_bad: Cell::new(false),
            fileops: RefCell::new(None),
            fresh_home: Cell::new(false),
            suppress_header: Cell::new(false),
            pending_trash_delete: RefCell::new(None),
            openwith_anchor: RefCell::new(None),
            quit: RefCell::new(QuitCoordinator::default()),
            agent: RefCell::new(crate::agent::AgentRuntime::new("gtk-test".to_string())),
            agent_poll: RefCell::new(None),
            update: RefCell::new(Some(update::UpdateRuntime::idle())),
            archive_cache: Rc::new(crate::folder::archive::Cache::new()),
            archive_passwords: Arc::new(fm_core::archive::PasswordStore::new()),
            command_job: Cell::new(None),
            reserved_job: RefCell::new(None),
            pending_authorization: RefCell::new(None),
            pending_runs: RefCell::new(HashMap::new()),
            next_work_id: Cell::new(0),
            pending_nav: RefCell::new(None),
            last_failure: RefCell::new(None),
            search: runtime,
            search_poll: RefCell::new(None),
            search_in_poll: Cell::new(false),
            clipboard_reader: Rc::new(NoClipboard),
            volumes: RefCell::new(crate::volumes::Volumes::new(Rc::new(
                crate::volumes::HeadlessBackend,
            ))),
            known_mount_roots: RefCell::new(HashSet::new()),
            admin_mounted: Cell::new(false),
            portal: false,
            keep_running: RefCell::new(None),
            keep_requested: Cell::new(false),
            job_close_answered: Cell::new(false),
            last_job_summary: RefCell::new(None),
            headless: false,
            trash_pages: RefCell::new(BTreeSet::new()),
            native_nav_evidence_uses: Cell::new(0),
            #[cfg(test)]
            dirty_preview_overrides: RefCell::new(Vec::new()),
        });
        *process.fileops.borrow_mut() = Some(FileOps::new_manual(&process));
        process.install_volume_wiring();
        let weak = Rc::downgrade(&process);
        process.search.set_wake(move || {
            if let Some(process) = weak.upgrade() {
                process.ensure_search_poll();
            }
        });
        process
    }

    /// Build the real window without presenting it or dispatching through
    /// `GApplication`. This is the production widget tree with an owned
    /// `GMainContext`, not a headless stand-in.
    fn seed_gtk_window(process: &Rc<Process>, folder: PathBuf) -> WindowId {
        let events = process
            .workspace
            .borrow_mut()
            .window_new(Some(folder))
            .expect("gtk test window");
        let id = events
            .iter()
            .find_map(|event| match event {
                Event::WindowOpened(id) => Some(*id),
                _ => None,
            })
            .expect("window id");
        let application = process.application.as_ref().expect("test application");
        let ui = WindowUi::new(process, application, id);
        process.windows.borrow_mut().insert(id, ui.clone());
        ui.refresh_header(false);
        ui.update_content();
        id
    }

    fn headless_search_process_with(
        scratch: &SearchScratch,
        runtime: Rc<crate::search::SearchRuntime>,
    ) -> Rc<Process> {
        Process::headless_with_search(
            scratch.root.join("config.toml"),
            scratch.root.join("home"),
            Rc::new(NoClipboard),
            runtime,
        )
    }

    fn gated_search_process(
        scratch: &SearchScratch,
        activation_gate: Option<Arc<crate::search::test_support::Gate>>,
        root_gate: Option<Arc<crate::search::test_support::Gate>>,
    ) -> Rc<Process> {
        use crate::search::{ActivationRunner, EvidencePool, RootRunner, SearchService};

        let activation: ActivationRunner = Arc::new(move |path: &Path| {
            if let Some(gate) = &activation_gate {
                gate.block();
            }
            crate::search::resolve_native_navigation(path)
        });
        let root: RootRunner = Arc::new(move |path: &Path, expected: Option<&Path>| {
            if let Some(gate) = &root_gate {
                gate.block();
            }
            crate::search::check_root_lifetime(path, expected)
        });
        let runtime = Rc::new(crate::search::SearchRuntime::with_evidence(
            Arc::new(SearchService::new()),
            Arc::new(EvidencePool::with_runners(activation, root)),
        ));
        headless_search_process_with(scratch, runtime)
    }

    fn apply_workspace(
        process: &Rc<Process>,
        result: Result<Vec<Event>, fm_core::workspace::WorkspaceError>,
    ) {
        let events = result.expect("workspace operation");
        process.apply_events(&events);
    }

    fn write_fixture(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture parent");
        }
        std::fs::write(path, b"fixture").expect("fixture");
    }

    fn wait_for_search(process: &Rc<Process>, window: WindowId) -> SearchView {
        for _ in 0..300 {
            process.poll_search_for_tests();
            if let Some(view) = process.search_view_for_tests(window)
                && matches!(
                    view.phase,
                    crate::search::SearchPhase::Complete
                        | crate::search::SearchPhase::Partial(_)
                        | crate::search::SearchPhase::Unavailable(_)
                )
            {
                return view;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("search did not reach a terminal phase");
    }

    fn wait_for_activation(process: &Rc<Process>, window: WindowId) {
        for _ in 0..300 {
            process.poll_search_for_tests();
            match process.search_view_for_tests(window) {
                None => return,
                Some(view) if view.notice.is_some() => return,
                _ => {}
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("activation neither navigated nor explained its failure");
    }

    fn activate_and_wait(process: &Rc<Process>, window: WindowId, generation: u64, index: usize) {
        process.search_activate(window, generation, index);
        wait_for_activation(process, window);
    }

    fn wait_for_root_revocation(process: &Rc<Process>, window: WindowId) {
        for _ in 0..300 {
            process.poll_search_for_tests();
            if process.search_view_for_tests(window).is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the removed search root did not revoke its page");
    }

    fn wait_for_gate(gate: &Arc<crate::search::test_support::Gate>) {
        for _ in 0..500 {
            if gate.entered() > 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the blocking search worker never entered the source");
    }

    fn wait_for_gate_idle(gate: &Arc<crate::search::test_support::Gate>) {
        for _ in 0..500 {
            if gate.entered() == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the blocking search worker did not leave the source");
    }

    fn start_search(process: &Rc<Process>, window: WindowId, query: &str) {
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new(
                "search.open",
                vec![("query".to_string(), query.to_string())],
            ),
        );
    }

    #[test]
    fn split_tile_search_activates_the_exact_duplicate_in_the_focused_tile() {
        let scratch = search_scratch("split-exact");
        let first = scratch.root.join("first");
        let second = scratch.root.join("second");
        write_fixture(&first.join("report-one.txt"));
        write_fixture(&second.join("left/report.txt"));
        write_fixture(&second.join("right/report.txt"));
        let process = headless_search_process(&scratch);
        let a = process.seed_window(first.clone());
        let b = process.seed_window(first.clone());
        process.focus_window_for_tests(a);

        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_new(Some(second.clone()))
        };
        apply_workspace(&process, events);
        let second_tab = process.window_snapshot(a).expect("window A").focused_tab;
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            let mut events = workspace.pill_ctrl_click(0).expect("select first pill");
            events.extend(workspace.pill_ctrl_click(1).expect("select second pill"));
            events.extend(workspace.group_split().expect("split the two tiles"));
            events
        };
        process.apply_events(&events);
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.focus_tab(second_tab)
        };
        apply_workspace(&process, events);

        let before_b = process.window_snapshot(b).expect("window B");
        start_search(&process, a, "report");
        let view = wait_for_search(&process, a);
        assert_eq!(view.root, second);
        assert_eq!(view.rows, 2, "only the focused tile's folder is scanned");
        let paths = process.search_result_paths_for_tests(a);
        assert!(paths.contains(&second.join("left/report.txt")));
        assert!(paths.contains(&second.join("right/report.txt")));
        assert!(paths.iter().all(|path| !path.starts_with(&first)));
        let index = paths
            .iter()
            .position(|path| path == &second.join("right/report.txt"))
            .expect("right duplicate");

        activate_and_wait(&process, a, view.generation, index);

        let after_a = process.window_snapshot(a).expect("window A");
        let tab = after_a.tab(after_a.focused_tab).expect("focused tab");
        assert_eq!(tab.folder, second.join("right"));
        assert_eq!(
            tab.selection.names,
            std::collections::BTreeSet::from([OsString::from("report.txt")])
        );
        assert!(process.search_view_for_tests(a).is_none());

        let after_b = process.window_snapshot(b).expect("window B");
        assert_eq!(after_b.focused_tab, before_b.focused_tab);
        assert_eq!(after_b.pills.len(), before_b.pills.len());
        let before_tab = before_b.tab(before_b.focused_tab).expect("B tab");
        let after_tab = after_b.tab(after_b.focused_tab).expect("B tab");
        assert_eq!(after_tab.folder, before_tab.folder);
        assert_eq!(after_tab.selection, before_tab.selection);
    }

    #[test]
    fn opening_search_without_a_query_does_not_start_a_scan() {
        let scratch = search_scratch("open-only");
        let folder = scratch.root.join("folder");
        write_fixture(&folder.join("report.txt"));
        let process = headless_search_process(&scratch);
        let window = process.seed_window(folder);
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new("search.open", Vec::new()),
        );
        assert!(
            process.search_view_for_tests(window).is_none(),
            "opening the entry must not scan until a nonempty query is submitted"
        );
    }

    #[test]
    fn a_removed_root_closes_the_session_with_a_search_unavailable_notice() {
        use crate::search::test_support::TestSource;
        use crate::search::{SearchRuntime, SearchService};
        use fm_core::folder_size::SystemClock;

        let scratch = search_scratch("root-gone");
        let source = TestSource::new();
        // The model still names the folder, but the injected source reports it
        // as missing. No second search may reopen the page after this.
        let service = Arc::new(SearchService::with_parts(
            Arc::new(source),
            Arc::new(SystemClock),
        ));
        let process =
            headless_search_process_with(&scratch, Rc::new(SearchRuntime::with_service(service)));
        let window = process.seed_window(PathBuf::from("/missing"));
        start_search(&process, window, "anything");
        for _ in 0..300 {
            process.poll_search_for_tests();
            if process.search_view_for_tests(window).is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("a removed root left its search session open");
    }

    #[test]
    fn activating_a_file_already_in_the_focused_folder_selects_it() {
        let scratch = search_scratch("same-folder");
        let folder = scratch.root.join("folder");
        write_fixture(&folder.join("report.txt"));
        write_fixture(&folder.join("other.txt"));
        let process = headless_search_process(&scratch);
        let window = process.seed_window(folder.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(view.rows, 1);
        activate_and_wait(&process, window, view.generation, 0);

        let after = process.window_snapshot(window).expect("window");
        let tab = after.tab(after.focused_tab).expect("tab");
        assert_eq!(tab.folder, folder);
        assert_eq!(
            tab.selection.names,
            std::collections::BTreeSet::from([OsString::from("report.txt")])
        );
    }

    #[test]
    fn a_result_preview_never_mutates_the_hidden_selection_and_obeys_the_dirty_guard() {
        let scratch = search_scratch("preview-guard");
        let folder = scratch.root.join("folder");
        write_fixture(&folder.join("kept.txt"));
        let process = headless_search_process(&scratch);
        let window = process.seed_window(folder.clone());
        start_search(&process, window, "kept");
        let view = wait_for_search(&process, window);
        let before = process.window_snapshot(window).expect("window");
        let before_tab = before
            .tab(before.focused_tab)
            .expect("tab")
            .selection
            .clone();
        let selection = process
            .search_selection_for_tests(window, view.generation, 0)
            .expect("exact preview selection");
        assert_eq!(selection, Selection::file(folder.join("kept.txt")));
        let after = process.window_snapshot(window).expect("window");
        assert_eq!(
            after.tab(after.focused_tab).expect("tab").selection,
            before_tab,
            "selecting a result never changes the hidden folder selection"
        );

        let mut dirty = dirty_preview("/tmp/gimbal-search-dirty.txt");
        let ticket = dirty.select_user(selection);
        assert!(ticket.is_none(), "the dirty guard refuses the navigation");
        assert!(dirty.is_dirty());
        assert_eq!(
            dirty.current_document().expect("dirty document").path,
            PathBuf::from("/tmp/gimbal-search-dirty.txt")
        );

        for command in ["file.undo", "preview.edit"] {
            let outcome = process.dispatch_with_outcome(
                window,
                Caller::Ui,
                &Invocation::new(command, Vec::new()),
            );
            assert!(
                matches!(outcome, Outcome::Failed(ref message)
                    if message.contains("unavailable while search results are shown")),
                "{command} was not refused with a readable explanation: {outcome:?}"
            );
        }

        let before_generation = process
            .search_view_for_tests(window)
            .expect("active search")
            .generation;
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new("nav.refresh", Vec::new()),
        );
        assert_eq!(outcome, Outcome::Done);
        let after_generation = process
            .search_view_for_tests(window)
            .expect("restarted search")
            .generation;
        assert_ne!(before_generation, after_generation);
    }

    #[test]
    fn tab_folder_and_window_changes_revoke_a_waiting_search() {
        use crate::search::test_support::{Gate, TestSource};
        use crate::search::{SearchRuntime, SearchService};
        use fm_core::folder_size::SystemClock;

        let scratch = search_scratch("revoke");
        let gate = Arc::new(Gate::default());
        let source = TestSource::new()
            .with_gate(gate.clone())
            .dir("/search/root", &["/search/root/x.txt"])
            .file("/search/root/x.txt", 1)
            .block("/search/root")
            .dir("/search/other", &[]);
        let service = Arc::new(SearchService::with_parts(
            Arc::new(source),
            Arc::new(SystemClock),
        ));
        let process =
            headless_search_process_with(&scratch, Rc::new(SearchRuntime::with_service(service)));
        let window = process.seed_window(PathBuf::from("/search/root"));

        start_search(&process, window, "x");
        wait_for_gate(&gate);
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_new(Some(PathBuf::from("/search/other")))
        };
        apply_workspace(&process, events);
        assert!(
            process.search_view_for_tests(window).is_none(),
            "a tab change revokes the waiting search"
        );
        gate.release();
        wait_for_gate_idle(&gate);
        process.poll_search_for_tests();
        assert!(process.search_view_for_tests(window).is_none());

        gate.reset();
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.nav_go(PathBuf::from("/search/root"), None)
        };
        apply_workspace(&process, events);
        start_search(&process, window, "x");
        wait_for_gate(&gate);
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.nav_go(PathBuf::from("/search/other"), None)
        };
        apply_workspace(&process, events);
        assert!(
            process.search_view_for_tests(window).is_none(),
            "a folder change revokes the waiting search"
        );
        gate.release();

        gate.reset();
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.nav_go(PathBuf::from("/search/root"), None)
        };
        apply_workspace(&process, events);
        start_search(&process, window, "x");
        wait_for_gate(&gate);
        process.close_window_for_tests(window);
        assert!(
            process.search_view_for_tests(window).is_none(),
            "closing the window revokes the waiting search"
        );
        gate.release();
        wait_for_gate_idle(&gate);
    }

    #[test]
    fn a_blocked_activation_leaves_control_responsive_and_clear_makes_it_inert() {
        let scratch = search_scratch("activation-clear");
        let folder = scratch.root.join("folder");
        write_fixture(&folder.join("report.txt"));
        let gate = Arc::new(crate::search::test_support::Gate::default());
        let process = gated_search_process(&scratch, Some(gate.clone()), None);
        let window = process.seed_window(folder.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);

        process.search_activate(window, view.generation, 0);
        wait_for_gate(&gate);
        // The GTK/control loop still processes a normal command while the
        // native lookup is inside the worker gate.
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new("nav.focus-path", Vec::new()),
        );
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(
            process.native_nav_evidence_uses_for_tests(),
            0,
            "no navigation starts before the worker returns"
        );
        assert!(process.search_view_for_tests(window).is_some());

        process.cancel_search(window);
        gate.release();
        wait_for_gate_idle(&gate);
        process.poll_search_for_tests();
        let after = process.window_snapshot(window).expect("window");
        let tab = after.tab(after.focused_tab).expect("tab");
        assert_eq!(tab.folder, folder);
        assert!(tab.selection.names.is_empty());
        assert!(process.search_view_for_tests(window).is_none());
    }

    #[test]
    fn replacement_tab_move_and_window_close_make_late_activation_inert() {
        // Replacement.
        let scratch = search_scratch("activation-replace");
        let folder = scratch.root.join("folder");
        write_fixture(&folder.join("report.txt"));
        write_fixture(&folder.join("other.txt"));
        let gate = Arc::new(crate::search::test_support::Gate::default());
        let process = gated_search_process(&scratch, Some(gate.clone()), None);
        let window = process.seed_window(folder.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        process.search_activate(window, view.generation, 0);
        wait_for_gate(&gate);
        start_search(&process, window, "other");
        gate.release();
        wait_for_gate_idle(&gate);
        let replaced = wait_for_search(&process, window);
        assert_eq!(replaced.query, "other");
        let after = process.window_snapshot(window).expect("window");
        let tab = after.tab(after.focused_tab).expect("tab");
        assert_eq!(tab.folder, folder, "the old activation never navigated");
        assert!(tab.selection.names.is_empty());

        // Tab move (the moved pill takes focus, a target change).
        gate.reset();
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_new(Some(folder.clone()))
        };
        apply_workspace(&process, events);
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_focus(0)
        };
        apply_workspace(&process, events);
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        process.search_activate(window, view.generation, 0);
        wait_for_gate(&gate);
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_move(1, 0)
        };
        apply_workspace(&process, events);
        gate.release();
        wait_for_gate_idle(&gate);
        process.poll_search_for_tests();
        assert!(
            process.search_view_for_tests(window).is_none(),
            "a tab move revokes the activation page"
        );

        // Window close.
        gate.reset();
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_focus(0)
        };
        apply_workspace(&process, events);
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        process.search_activate(window, view.generation, 0);
        wait_for_gate(&gate);
        process.close_window_for_tests(window);
        gate.release();
        wait_for_gate_idle(&gate);
        process.poll_search_for_tests();
        assert!(process.search_view_for_tests(window).is_none());
    }

    #[test]
    fn one_pending_activation_is_deduplicated_and_a_different_result_is_busy() {
        let scratch = search_scratch("activation-busy");
        let folder = scratch.root.join("folder");
        write_fixture(&folder.join("report-one.txt"));
        write_fixture(&folder.join("report-two.txt"));
        let gate = Arc::new(crate::search::test_support::Gate::default());
        let process = gated_search_process(&scratch, Some(gate.clone()), None);
        let window = process.seed_window(folder);
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(view.rows, 2);

        process.search_activate(window, view.generation, 0);
        wait_for_gate(&gate);
        // The same result is absorbed rather than queued twice.
        process.search_activate(window, view.generation, 0);
        // A different result must not accumulate behind the blocked one.
        process.search_activate(window, view.generation, 1);
        let view = process.search_view_for_tests(window).expect("page");
        assert!(
            view.notice
                .as_deref()
                .is_some_and(|notice| notice.contains("already being checked")),
            "{view:?}"
        );
        assert_eq!(gate.entered(), 1, "only one lookup entered the gate");
        process.cancel_search(window);
        gate.release();
        wait_for_gate_idle(&gate);
        process.poll_search_for_tests();
        assert_eq!(process.native_nav_evidence_uses_for_tests(), 0);
    }

    #[test]
    fn a_vanished_result_explains_without_navigating_or_closing_the_page() {
        let scratch = search_scratch("activation-vanished");
        let folder = scratch.root.join("folder");
        let target = folder.join("report.txt");
        write_fixture(&target);
        let gate = Arc::new(crate::search::test_support::Gate::default());
        let process = gated_search_process(&scratch, Some(gate.clone()), None);
        let window = process.seed_window(folder.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        process.search_activate(window, view.generation, 0);
        wait_for_gate(&gate);
        std::fs::remove_file(&target).expect("remove owned fixture");
        gate.release();
        wait_for_gate_idle(&gate);
        wait_for_activation(&process, window);

        let view = process
            .search_view_for_tests(window)
            .expect("the results page stays open");
        assert!(
            view.notice
                .as_deref()
                .is_some_and(|notice| notice.contains("no longer exists")),
            "{view:?}"
        );
        let after = process.window_snapshot(window).expect("window");
        let tab = after.tab(after.focused_tab).expect("tab");
        assert_eq!(tab.folder, folder);
        assert!(tab.selection.names.is_empty());
        assert_eq!(process.native_nav_evidence_uses_for_tests(), 0);
    }

    #[test]
    fn directory_and_symlink_results_activate_the_exact_path() {
        let scratch = search_scratch("activation-links");
        let root = scratch.root.join("search-root");
        let target = root.join("target-dir");
        std::fs::create_dir_all(&target).expect("target directory");
        let link = root.join("link-dir");
        std::os::unix::fs::symlink(&target, &link).expect("owned symlink");
        let process = headless_search_process(&scratch);
        let window = process.seed_window(root.clone());

        start_search(&process, window, "target-dir");
        let view = wait_for_search(&process, window);
        activate_and_wait(&process, window, view.generation, 0);
        let after = process.window_snapshot(window).expect("window");
        assert_eq!(after.tab(after.focused_tab).expect("tab").folder, target);

        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.nav_go(root.clone(), None)
        };
        apply_workspace(&process, events);
        start_search(&process, window, "link-dir");
        let view = wait_for_search(&process, window);
        activate_and_wait(&process, window, view.generation, 0);
        let after = process.window_snapshot(window).expect("window");
        assert_eq!(
            after.tab(after.focused_tab).expect("tab").folder,
            link,
            "a symlink result navigates through its original exact path"
        );
    }

    #[test]
    fn invalid_utf8_duplicate_paths_reach_nav_go_through_the_registry() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let scratch = search_scratch("native-registry");
        let parent_a = scratch.root.join(OsStr::from_bytes(b"left-\xfd"));
        let parent_b = scratch.root.join(OsStr::from_bytes(b"right-\xfe"));
        let name = OsStr::from_bytes(b"report-\xff.txt");
        write_fixture(&parent_a.join(name));
        write_fixture(&parent_b.join(name));
        let process = headless_search_process(&scratch);
        let window = process.seed_window(scratch.root.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(view.rows, 2, "both native duplicate names are retained");
        let paths = process.search_result_paths_for_tests(window);
        let index = paths
            .iter()
            .position(|path| path == &parent_b.join(name))
            .expect("the exact right duplicate");
        let before = process.native_nav_evidence_uses_for_tests();
        activate_and_wait(&process, window, view.generation, index);

        assert_eq!(
            process.native_nav_evidence_uses_for_tests(),
            before + 1,
            "the real nav.go handler consumed validated native evidence"
        );
        let after = process.window_snapshot(window).expect("window");
        let tab = after.tab(after.focused_tab).expect("tab");
        assert_eq!(tab.folder, parent_b);
        assert_eq!(
            tab.selection.names,
            std::collections::BTreeSet::from([name.to_os_string()])
        );
    }

    #[test]
    fn native_navigation_evidence_is_bound_to_the_validated_text_and_caller() {
        let scratch = search_scratch("native-binding");
        let folder = scratch.root.join("folder");
        let target = folder.join("report.txt");
        write_fixture(&target);
        let process = headless_search_process(&scratch);
        let window = process.seed_window(scratch.root.clone());
        let select = Some(std::ffi::OsString::from("report.txt"));
        let before = process.native_nav_evidence_uses_for_tests();

        // The registry refuses a relative path before any handler runs.
        process.set_pending_nav_evidence_for_tests(
            "relative".to_string(),
            folder.clone(),
            select.clone(),
            Caller::Ui,
        );
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new("nav.go", vec![("path".to_string(), "relative".to_string())]),
        );
        assert!(matches!(outcome, Outcome::Error(_)));
        assert_eq!(process.native_nav_evidence_uses_for_tests(), before);
        process.set_pending_nav_target(None);

        // A different caller cannot consume UI-only evidence.
        process.set_pending_nav_evidence_for_tests(
            "/tmp/valid".to_string(),
            folder.clone(),
            select.clone(),
            Caller::Ui,
        );
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Agent,
            &Invocation::new(
                "nav.go",
                vec![("path".to_string(), "/tmp/valid".to_string())],
            ),
        );
        assert!(matches!(outcome, Outcome::Failed(_)));
        assert_eq!(process.native_nav_evidence_uses_for_tests(), before);

        // A changed text target fails instead of falling back to the old one.
        process.set_pending_nav_evidence_for_tests(
            "/tmp/valid".to_string(),
            folder.clone(),
            select.clone(),
            Caller::Ui,
        );
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new(
                "nav.go",
                vec![("path".to_string(), "/tmp/other".to_string())],
            ),
        );
        assert!(matches!(outcome, Outcome::Failed(_)));
        assert_eq!(process.native_nav_evidence_uses_for_tests(), before);
        let after = process.window_snapshot(window).expect("window");
        assert_eq!(
            after.tab(after.focused_tab).expect("tab").folder,
            scratch.root,
            "a refused payload never moves the hidden folder"
        );

        // The matching validated text reaches the handler with the exact
        // native selection and is counted once.
        process.set_pending_nav_evidence_for_tests(
            "/tmp/valid".to_string(),
            folder.clone(),
            select.clone(),
            Caller::Ui,
        );
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new(
                "nav.go",
                vec![("path".to_string(), "/tmp/valid".to_string())],
            ),
        );
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(process.native_nav_evidence_uses_for_tests(), before + 1);
        let after = process.window_snapshot(window).expect("window");
        let tab = after.tab(after.focused_tab).expect("tab");
        assert_eq!(tab.folder, folder);
        assert_eq!(
            tab.selection.names,
            std::collections::BTreeSet::from([std::ffi::OsString::from("report.txt")])
        );
    }

    #[test]
    fn a_completed_search_revokes_when_its_root_is_removed() {
        let scratch = search_scratch("root-complete");
        let root = scratch.root.join("search-root");
        write_fixture(&root.join("report.txt"));
        let process = headless_search_process(&scratch);
        let window = process.seed_window(root.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(
            view.phase,
            crate::search::SearchPhase::Complete,
            "the page starts completed"
        );
        assert_eq!(process.search_monitor_count_for_tests(), 1);
        std::fs::remove_dir_all(&root).expect("remove owned root");
        process.search_root_event_for_tests(window);
        wait_for_root_revocation(&process, window);
        assert_eq!(process.search_monitor_count_for_tests(), 0);
    }

    #[test]
    fn a_partial_search_revokes_when_its_root_is_removed() {
        use crate::search::{SearchRuntime, SearchService};
        use fm_core::search::SearchLimits;

        let scratch = search_scratch("root-partial");
        let root = scratch.root.join("search-root");
        write_fixture(&root.join("report-one.txt"));
        write_fixture(&root.join("report-two.txt"));
        let runtime = Rc::new(SearchRuntime::with_service(Arc::new(SearchService::new())));
        runtime.set_limits_for_tests(SearchLimits {
            max_visited: 1,
            ..SearchLimits::default()
        });
        let process = headless_search_process_with(&scratch, runtime);
        let window = process.seed_window(root.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert!(
            matches!(view.phase, crate::search::SearchPhase::Partial(_)),
            "{view:?}"
        );
        std::fs::remove_dir_all(&root).expect("remove owned root");
        process.search_root_event_for_tests(window);
        wait_for_root_revocation(&process, window);
    }

    #[test]
    fn a_removed_root_alias_revokes_its_completed_search() {
        let scratch = search_scratch("root-alias");
        let real = scratch.root.join("real-root");
        write_fixture(&real.join("report.txt"));
        let alias = scratch.root.join("alias-root");
        std::os::unix::fs::symlink(&real, &alias).expect("owned alias");
        let process = headless_search_process(&scratch);
        let window = process.seed_window(alias.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(view.root, alias);
        assert!(view.walked_root.is_some());
        std::fs::remove_file(&alias).expect("remove owned alias");
        process.search_root_event_for_tests(window);
        wait_for_root_revocation(&process, window);
    }

    #[test]
    fn a_removed_root_revokes_a_pending_activation() {
        let scratch = search_scratch("root-activation");
        let root = scratch.root.join("search-root");
        write_fixture(&root.join("report.txt"));
        let gate = Arc::new(crate::search::test_support::Gate::default());
        let process = gated_search_process(&scratch, Some(gate.clone()), None);
        let window = process.seed_window(root.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        process.search_activate(window, view.generation, 0);
        wait_for_gate(&gate);
        std::fs::remove_dir_all(&root).expect("remove owned root");
        process.search_root_event_for_tests(window);
        wait_for_root_revocation(&process, window);
        gate.release();
        wait_for_gate_idle(&gate);
        process.poll_search_for_tests();
        assert!(process.search_view_for_tests(window).is_none());
        assert_eq!(process.native_nav_evidence_uses_for_tests(), 0);
    }

    #[test]
    fn stale_root_evidence_cannot_close_a_replacement_session() {
        let scratch = search_scratch("root-stale");
        let root_a = scratch.root.join("root-a");
        let root_b = scratch.root.join("root-b");
        write_fixture(&root_a.join("report.txt"));
        write_fixture(&root_b.join("other.txt"));
        let gate = Arc::new(crate::search::test_support::Gate::default());
        let process = gated_search_process(&scratch, None, Some(gate.clone()));
        let window = process.seed_window(root_a.clone());
        start_search(&process, window, "report");
        let first = wait_for_search(&process, window);
        assert_eq!(first.root, root_a);
        process.search_root_event_for_tests(window);
        process.poll_search_for_tests();
        wait_for_gate(&gate);
        std::fs::remove_dir_all(&root_a).expect("remove owned old root");

        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.nav_go(root_b.clone(), None)
        };
        apply_workspace(&process, events);
        start_search(&process, window, "other");
        let replacement = wait_for_search(&process, window);
        assert_eq!(replacement.root, root_b);
        assert_eq!(replacement.query, "other");

        gate.release();
        wait_for_gate_idle(&gate);
        for _ in 0..20 {
            process.poll_search_for_tests();
        }
        let still = process
            .search_view_for_tests(window)
            .expect("the replacement session survives the old root evidence");
        assert_eq!(still.root, root_b);
        assert_eq!(still.query, "other");
    }

    #[test]
    fn search_monitors_are_torn_down_on_replacement_clear_and_window_close() {
        let scratch = search_scratch("monitor-teardown");
        let root_a = scratch.root.join("root-a");
        let root_b = scratch.root.join("root-b");
        write_fixture(&root_a.join("a.txt"));
        write_fixture(&root_b.join("b.txt"));
        let process = headless_search_process(&scratch);
        let a = process.seed_window(root_a.clone());
        let b = process.seed_window(root_b.clone());
        start_search(&process, a, "a");
        let _ = wait_for_search(&process, a);
        start_search(&process, b, "b");
        let _ = wait_for_search(&process, b);
        assert_eq!(process.search_monitor_count_for_tests(), 2);

        start_search(&process, a, "a2");
        assert_eq!(
            process.search_monitor_count_for_tests(),
            2,
            "replacement drops the old monitor before installing one"
        );
        process.cancel_search(a);
        assert_eq!(process.search_monitor_count_for_tests(), 1);
        process.close_window_for_tests(b);
        assert_eq!(process.search_monitor_count_for_tests(), 0);
    }

    fn gtk_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A background menu's button rows. The popover's child is the capped
    /// scroller (P2aw), whose auto-added viewport holds the menu
    /// (gtkscrolledwindow.c:4394).
    fn menu_rows(popover: &gtk::Popover) -> Vec<gtk::Button> {
        let viewport = popover
            .child()
            .and_downcast::<gtk::ScrolledWindow>()
            .expect("the capped scroller")
            .child()
            .and_downcast::<gtk::Viewport>()
            .expect("the scroller's viewport");
        viewport
            .child()
            .expect("the menu")
            .observe_children()
            .snapshot()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .collect()
    }

    #[test]
    fn new_folder_menu_keeps_the_click_position_and_creates_the_folder() {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "app::tests::new_folder_menu_keeps_the_click_position_and_creates_the_folder_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned New Folder widget process");
        assert!(
            output.status.success(),
            "the New Folder regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn new_folder_menu_keeps_the_click_position_and_creates_the_folder_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the New Folder regression needs a GTK display");
        adw::init().expect("libadwaita init");
        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.NewFolderWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let scratch = search_scratch("new-folder");
        let folder = scratch.root.join("home");
        let process = gtk_search_process(
            &scratch,
            &application,
            Rc::new(crate::search::SearchRuntime::production()),
        );
        let window = seed_gtk_window(&process, folder.clone());
        let ui = process.window(window).expect("real window");
        ui.present();
        let context = glib::MainContext::default();
        let anchor = ui.content().widget().upcast_ref::<gtk::Widget>();
        let (x, y) = (40, 60);
        process.right_click_background(
            window,
            None,
            folder.clone(),
            anchor,
            (f64::from(x), f64::from(y)),
        );
        let menu = anchor
            .last_child()
            .and_downcast::<gtk::Popover>()
            .expect("background menu");
        let new_folder = menu_rows(&menu)
            .into_iter()
            .find(|button| {
                button
                    .child()
                    .and_then(|row| row.last_child())
                    .and_downcast::<gtk::Label>()
                    .is_some_and(|label| label.text() == "New Folder…")
            })
            .expect("New Folder menu item");
        new_folder.emit_clicked();
        assert!(
            menu.parent().is_none(),
            "the menu closes before the name form opens"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let popover = loop {
            context.iteration(false);
            if let Some(popover) = anchor.last_child().and_downcast::<gtk::Popover>() {
                break popover;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the name form never opened"
            );
        };
        assert_eq!(
            popover.pointing_to(),
            (true, gtk::gdk::Rectangle::new(x, y, 1, 1))
        );
        let body = popover.child().expect("name form");
        body.first_child()
            .and_downcast::<gtk::Entry>()
            .expect("folder name")
            .set_text("fresh");
        body.last_child()
            .and_then(|row| row.last_child())
            .and_downcast::<gtk::Button>()
            .expect("Create button")
            .emit_clicked();
        assert!(
            popover.parent().is_none(),
            "the name form closes after Create"
        );

        let fileops = process.fileops().expect("file operation worker");
        let created = folder.join("fresh");
        while !created.is_dir() {
            let _ = fileops.poll_for_tests();
            assert!(
                std::time::Instant::now() < deadline,
                "Create never made the folder"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        ui.window().close();
    }

    #[test]
    fn a_cancel_after_a_quit_that_was_called_off_is_an_ordinary_one() {
        let scratch = search_scratch("quit-called-off-outer");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "app::tests::a_cancel_after_a_quit_that_was_called_off_is_an_ordinary_one_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("GIMBAL_TEST_JOBS", scratch.root.join("jobs"))
            .output()
            .expect("the owned quit process");
        assert!(
            output.status.success(),
            "the quit regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process with its own folder for journals"]
    fn a_cancel_after_a_quit_that_was_called_off_is_an_ordinary_one_inner() {
        let jobs = PathBuf::from(std::env::var_os("GIMBAL_TEST_JOBS").expect("a scratch folder"));
        // Not on the target's drive, where a copy takes no time.
        let far = PathBuf::from(format!("/dev/shm/gimbal-quit-{}", std::process::id()));
        std::fs::create_dir_all(&far).expect("the other drive's folder");
        // Removed at the end, whatever happens.
        let _far = SearchScratch { root: far.clone() };
        std::fs::write(far.join("big.bin"), vec![7; 512 << 20]).expect("a big file");
        let scratch = search_scratch("quit-called-off");
        let process = headless_search_process(&scratch);
        let fileops = process.fileops().expect("file operation worker");
        let window = process.workspace.borrow_mut().window_new(None);
        window.expect("a window");
        let window = process.focused_window_id().expect("the window's id");
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !done() {
                let _ = fileops.poll_for_tests();
                gtk::glib::MainContext::default().iteration(false);
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        // Copy the big file, and return once a part of it has arrived.
        let begin = |name: &str| {
            let to = scratch.root.join(name);
            std::fs::create_dir(&to).expect("a target folder");
            let request = Request::Copy {
                paths: vec![far.join("big.bin")],
                to: to.clone(),
                scope: fm_core::admin::Scope::User,
                target_scope: fm_core::admin::Scope::User,
                helper: false,
            };
            fileops.submit(window, request, false, None);
            let begun = || fileops.busy().is_some_and(|busy| busy.done > 0);
            wait_for("the copy begins", &begun);
            to
        };
        let files = |folder: &Path| std::fs::read_dir(folder).map_or(0, |files| files.count());

        // Quit, Stop and Close: the job is kept for the next launch.
        begin("stopped");
        let asked = Rc::new(Cell::new(false));
        let next_question = asked.clone();
        process.stop_jobs_then(Box::new(move || next_question.set(true)));
        wait_for("the job stops", &|| asked.get());
        // Its record and the note about its partial file.
        assert_eq!(files(&jobs), 2);

        // Cancel in the unsaved-changes question: the app stays open. Later on
        // another job is cancelled, which is the end of it.
        let to = begin("cancelled");
        fileops.cancel_current();
        wait_for("the cancel", &|| fileops.busy().is_none());
        assert_eq!(files(&jobs), 2, "only the first job's");
        assert_eq!(files(&to), 0);
    }

    #[test]
    fn a_paste_that_does_nothing_says_why() {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "app::tests::a_paste_that_does_nothing_says_why_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned paste widget process");
        assert!(
            output.status.success(),
            "the paste regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn a_paste_that_does_nothing_says_why_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the paste regression needs a GTK display");
        adw::init().expect("libadwaita init");
        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.PasteWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let scratch = search_scratch("paste-fails");
        let folder = scratch.root.join("home");
        let process = gtk_search_process(
            &scratch,
            &application,
            Rc::new(crate::search::SearchRuntime::production()),
        );
        let window = seed_gtk_window(&process, folder);
        let ui = process.window(window).expect("real window");
        // The test process's clipboard reader always answers with an error.
        process.dispatch_for_window(
            window,
            Caller::Hotkey,
            Invocation::new("file.paste", Vec::new()),
        );
        assert_eq!(
            ui.content().status_text_for_tests(),
            "Nothing was pasted: the routing test has no clipboard"
        );

        // A job's failures stay until they're clicked: a key that does nothing
        // says why for its few seconds, and then they're back.
        let failed = "Copied 2 items, 1 failed";
        ui.show_summary(failed, Some("a.txt: no room".to_string()));
        process.dispatch_for_window(
            window,
            Caller::Hotkey,
            Invocation::new("file.paste", Vec::new()),
        );
        let text = || ui.content().status_text_for_tests();
        assert!(text().starts_with("Nothing was pasted"), "{}", text());
        process.dispatch_for_window(
            window,
            Caller::Hotkey,
            Invocation::new("file.trash", Vec::new()),
        );
        assert_eq!(text(), "Nothing is selected");
        let wait = std::time::Duration::from_millis(progress::SUMMARY_MS + 3000);
        let deadline = std::time::Instant::now() + wait;
        while text() == "Nothing is selected" && std::time::Instant::now() < deadline {
            gtk::glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(text(), failed);
        let details = ui.content().failure_details_for_tests();
        assert_eq!(details.as_deref(), Some("a.txt: no room"));

        // Another job takes them away.
        ui.content().begin_fileop();
        assert_ne!(text(), failed);
        assert_eq!(ui.content().failure_details_for_tests(), None);
        ui.window().close();
    }

    #[test]
    fn the_windows_commands_work_on_any_file_name() {
        let scratch = search_scratch("odd-names-outer");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "app::tests::the_windows_commands_work_on_any_file_name_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_DATA_HOME", scratch.root.join("data"))
            .output()
            .expect("the owned commands widget process");
        assert!(
            output.status.success(),
            "the file name regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Cut, copy, rename and delete, from a key and from the menu, on a name
    /// that isn't UTF-8 (an old zip's, or an old drive's).
    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn the_windows_commands_work_on_any_file_name_inner() {
        use std::os::unix::ffi::OsStringExt;
        let _guard = gtk_test_lock();
        gtk::init().expect("the file name regression needs a GTK display");
        adw::init().expect("libadwaita init");
        let data = gtk::glib::user_data_dir();
        let shown = data.display().to_string();
        assert!(shown.starts_with("/tmp/gimbal-search-ui-odd-names-outer"));
        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.NamesWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let scratch = search_scratch("odd-names");
        let folder = scratch.root.join("home");
        let odd = |bytes: &[u8]| OsString::from_vec(bytes.to_vec());
        let process = gtk_search_process(
            &scratch,
            &application,
            Rc::new(crate::search::SearchRuntime::production()),
        );
        let window = seed_gtk_window(&process, folder.clone());
        let ui = process.window(window).expect("real window");
        let fileops = process.fileops().expect("file operation worker");
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !done() {
                let _ = fileops.poll_for_tests();
                assert!(
                    std::time::Instant::now() < deadline,
                    "{what}: {}",
                    ui.content().status_text_for_tests()
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let select = |names: &[OsString]| {
            let events = process.workspace.borrow_mut().selection_all(names);
            process.apply_events(&events.expect("a selection"));
        };

        // A key with nothing selected says so.
        process.dispatch_for_window(
            window,
            Caller::Hotkey,
            Invocation::new("file.trash", Vec::new()),
        );
        assert_eq!(ui.content().status_text_for_tests(), "Nothing is selected");

        // A key, on a selection where one name is odd.
        let (one, plain) = (odd(b"Caf\x82.txt"), OsString::from("plain.txt"));
        for name in [&one, &plain] {
            std::fs::write(folder.join(name), "text").expect("a file");
        }
        select(&[one.clone(), plain.clone()]);
        for command in ["file.cut", "file.copy-to-clipboard"] {
            let outcome = process.dispatch_with_outcome(
                window,
                Caller::Hotkey,
                &Invocation::new(command, Vec::new()),
            );
            assert_eq!(outcome, Outcome::Done, "{command}");
        }
        process.dispatch_for_window(
            window,
            Caller::Hotkey,
            Invocation::new("file.trash", Vec::new()),
        );
        wait_for("both files go to the Trash", &|| {
            !folder.join(&one).exists() && !folder.join(&plain).exists()
        });
        assert!(data.join("Trash/files").join(&one).is_file());

        // The menu's own arguments: rename, then delete.
        std::fs::write(folder.join(&one), "text").expect("a file");
        let path = folder.join(&one);
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::with_paths(
                "file.rename",
                vec![
                    path_arg("path", &path),
                    ("name".to_string(), "Caf\u{e9}.txt".into()),
                ],
            ),
        );
        wait_for("the rename", &|| folder.join("Caf\u{e9}.txt").is_file());

        std::fs::write(&path, "text").expect("a file");
        let menu = menus::item_menu(
            &[menus::ItemInfo {
                path: path.clone(),
                is_dir: false,
                is_file: true,
                is_archive: false,
                browse_contents: false,
                owner_uid: None,
            }],
            None,
        );
        let delete = menu
            .iter()
            .find(|entry| entry.command == "file.trash")
            .expect("Move to Trash");
        let menus::MenuAction::Command(arguments) = &delete.action else {
            panic!("a command");
        };
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::with_paths("file.trash", arguments.clone()),
        );
        wait_for("the menu's delete", &|| !path.exists());
        ui.window().close();
    }

    #[test]
    fn new_file_menu_creates_a_zero_byte_file_through_the_ui_and_worker() {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "app::tests::new_file_menu_creates_a_zero_byte_file_through_the_ui_and_worker_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned New File widget process");
        assert!(
            output.status.success(),
            "the New File regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn new_file_menu_creates_a_zero_byte_file_through_the_ui_and_worker_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the New File regression needs a GTK display");
        adw::init().expect("libadwaita init");
        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.NewFileWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let scratch = search_scratch("new-file");
        let folder = scratch.root.join("home");
        let process = gtk_search_process(
            &scratch,
            &application,
            Rc::new(crate::search::SearchRuntime::production()),
        );
        let window = seed_gtk_window(&process, folder.clone());
        let ui = process.window(window).expect("real window");
        ui.present();
        let context = glib::MainContext::default();
        let anchor = ui.content().widget().upcast_ref::<gtk::Widget>();
        let (x, y) = (40, 60);
        process.right_click_background(
            window,
            None,
            folder.clone(),
            anchor,
            (f64::from(x), f64::from(y)),
        );
        let menu = anchor
            .last_child()
            .and_downcast::<gtk::Popover>()
            .expect("background menu");
        let new_file = menu_rows(&menu)
            .into_iter()
            .find(|button| {
                button
                    .child()
                    .and_then(|row| row.last_child())
                    .and_downcast::<gtk::Label>()
                    .is_some_and(|label| label.text() == "New File…")
            })
            .expect("New File menu item");
        new_file.emit_clicked();
        assert!(
            menu.parent().is_none(),
            "the menu closes before the file name form opens"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let popover = loop {
            context.iteration(false);
            if let Some(popover) = anchor.last_child().and_downcast::<gtk::Popover>() {
                break popover;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the file name form never opened"
            );
        };
        assert_eq!(
            popover.pointing_to(),
            (true, gtk::gdk::Rectangle::new(x, y, 1, 1))
        );
        let body = popover.child().expect("file name form");
        body.first_child()
            .and_downcast::<gtk::Entry>()
            .expect("file name")
            .set_text("empty.txt");
        body.last_child()
            .and_then(|row| row.last_child())
            .and_downcast::<gtk::Button>()
            .expect("Create button")
            .emit_clicked();
        assert!(
            popover.parent().is_none(),
            "the file name form closes after Create"
        );

        let fileops = process.fileops().expect("file operation worker");
        let created = folder.join("empty.txt");
        while !created.is_file() {
            let _ = fileops.poll_for_tests();
            assert!(
                std::time::Instant::now() < deadline,
                "Create never made the file"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            std::fs::metadata(&created).expect("created file").len(),
            0,
            "New File… must create a zero-byte file"
        );
        ui.window().close();
    }

    #[test]
    fn real_settings_menu_in_a_short_window_fits_inside_it() {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "app::tests::real_settings_menu_in_a_short_window_fits_inside_it_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned Settings cap widget process");
        assert!(
            output.status.success(),
            "the Settings cap regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_settings_menu_in_a_short_window_fits_inside_it_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the Settings cap regression needs a GTK display");
        adw::init().expect("libadwaita init");
        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.SettingsCapTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let scratch = search_scratch("settings-cap");
        let process = gtk_search_process(
            &scratch,
            &application,
            Rc::new(crate::search::SearchRuntime::production()),
        );
        let window = seed_gtk_window(&process, scratch.root.join("home"));
        let ui = process.window(window).expect("real window");
        let gtk_window = ui.window();
        gtk_window.set_default_size(600, 500);
        ui.present();
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while gtk_window.height() == 0 {
            context.iteration(false);
            assert!(
                std::time::Instant::now() < deadline,
                "the window never got its size"
            );
        }

        let scale = process.scale();
        let height = gtk_window.height();
        let width = gtk_window.width();

        // A menu shaped like Settings: rows, switches and wrapped notes until
        // it is far taller than the window the compositor gave the test.
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu.add_css_class("gl-menu");
        for row in 0..40 {
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            item.add_css_class("gl-menu-item");
            item.append(&gtk::Label::new(Some(&format!("Row {row}"))));
            item.append(&gtk::Switch::new());
            menu.append(&item);
        }
        let cap = crate::popup::menu_height_cap(scale, height, 0);
        assert!(
            cap > 0
                && cap <= height - crate::look::tokens::scaled(crate::look::tokens::GAP_M, scale),
            "the cap must leave one margin of the {height}-px window, got {cap}"
        );
        let scroller = crate::popup::capped_scroller(&menu, cap, width);
        let (_, scroller_height, _, _) = scroller.measure(gtk::Orientation::Vertical, width);
        assert!(
            scroller_height <= cap,
            "the capped scroller must stay within the cap: {scroller_height} px against {cap}"
        );
        assert_eq!(
            scroller.vscrollbar_policy(),
            gtk::PolicyType::Always,
            "content taller than the cap must scroll"
        );

        // The same menu, short: no scrollbar, and the natural height.
        let short = gtk::Box::new(gtk::Orientation::Vertical, 0);
        short.add_css_class("gl-menu");
        short.append(&gtk::Label::new(Some("Only one row")));
        let short_scroller = crate::popup::capped_scroller(&short, cap, width);
        assert_eq!(
            short_scroller.vscrollbar_policy(),
            gtk::PolicyType::Never,
            "content shorter than the cap must not scroll"
        );
        let (_, short_natural, _, _) = short.measure(gtk::Orientation::Vertical, width);
        let (_, short_scroller_height, _, _) =
            short_scroller.measure(gtk::Orientation::Vertical, width);
        assert!(
            short_scroller_height <= short_natural + 2,
            "a short menu must not gain height from the scroller: \
             {short_scroller_height} px against {short_natural}"
        );

        gtk_window.close();
    }

    /// The real widget/main-loop regression runs in its own process. GTK's
    /// `gtk::init` intentionally owns the process default main context for its
    /// lifetime, which would starve the other in-process GLib timer tests if
    /// this ran in the shared unit-test process.
    #[test]
    fn real_header_enter_shows_file_and_folder_rows_in_the_list_store() {
        let executable = std::env::current_exe().expect("the test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::real_header_enter_shows_file_and_folder_rows_in_the_list_store_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned widget regression process");
        assert!(
            output.status.success(),
            "the real GTK widget regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_header_enter_shows_file_and_folder_rows_in_the_list_store_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the widget regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let context = glib::MainContext::default();
        let scratch = search_scratch("gtk-entry");
        let root = scratch.root.join("tree");
        write_fixture(&root.join("report.txt"));
        write_fixture(&root.join("nested/report.txt"));
        std::fs::create_dir_all(root.join("report-folder")).expect("folder fixture");
        write_fixture(&root.join("unrelated.txt"));

        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.SearchWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let process = gtk_search_process(&scratch, &application, runtime);
        let window = seed_gtk_window(&process, root.clone());
        let ui = process.window(window).expect("real window");
        ui.window().present();

        // The same header command Click Search uses, then the entry's real
        // activate signal that Enter emits. No desktop input injection.
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new("search.open", Vec::new()),
        );
        assert!(ui.header().search_open_for_tests());
        let entry = ui.header().search_entry_for_tests().clone();
        entry.set_text("report");
        assert!(
            ui.header().search_hint_visible_for_tests(),
            "typing shows the Press Enter hint before submission"
        );
        assert!(
            process.search_view_for_tests(window).is_none(),
            "typing alone must not start a scan"
        );
        entry.emit_by_name::<()>("activate", &[]);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut view = None;
        while std::time::Instant::now() < deadline {
            context.iteration(false);
            view = process.search_view_for_tests(window);
            let count = ui.content().search_page().store_count_for_tests();
            if view.as_ref().is_some_and(|view| {
                matches!(
                    view.phase,
                    crate::search::SearchPhase::Complete | crate::search::SearchPhase::Partial(_)
                ) && count >= 3
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let view = view.expect("the real entry started a search");
        assert_eq!(view.root, root);
        assert_eq!(view.query, "report");
        assert!(
            matches!(
                view.phase,
                crate::search::SearchPhase::Complete | crate::search::SearchPhase::Partial(_)
            ),
            "the real main-loop poll never finished the scan: {view:?}"
        );
        let page = ui.content().search_page();
        assert_eq!(page.store_count_for_tests(), 3, "{view:?}");
        let mut names = page.row_texts_for_tests();
        names.sort();
        assert_eq!(
            names,
            vec![
                ("report-folder".to_string(), ".".to_string()),
                ("report.txt".to_string(), ".".to_string()),
                ("report.txt".to_string(), "nested".to_string()),
            ]
        );
        assert!(
            page.list_mapped_for_tests(),
            "the result list was never mapped in the visible search page"
        );
        assert!(
            !ui.header().search_hint_visible_for_tests(),
            "the submitted page hides the pre-submission hint"
        );
        assert_eq!(
            ui.content().visible_page_for_tests().as_deref(),
            Some("search")
        );

        // The same real entry now submits exact file and folder names. Both
        // files with the exact basename survive as separate native paths.
        for (query, expected) in [
            (
                "report.txt",
                vec![root.join("nested/report.txt"), root.join("report.txt")],
            ),
            ("report-folder", vec![root.join("report-folder")]),
        ] {
            entry.set_text(query);
            entry.emit_by_name::<()>("activate", &[]);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                context.iteration(false);
                if process.search_view_for_tests(window).is_some_and(|view| {
                    matches!(
                        view.phase,
                        crate::search::SearchPhase::Complete
                            | crate::search::SearchPhase::Partial(_)
                    ) && view.query == query
                }) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the exact {query:?} search did not finish"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(page.row_paths_for_tests(), expected, "query {query:?}");
        }

        // Reordering rows after an exact search must keep the selected native
        // path, not the old row index. This uses the same real store/model.
        page.begin(&SearchView {
            generation: 99,
            root: root.clone(),
            walked_root: None,
            query: "report".to_string(),
            rows: 0,
            total_matches: 0,
            truncated: false,
            visited: 0,
            skipped: 0,
            mounts_skipped: 0,
            examples: Vec::new(),
            phase: crate::search::SearchPhase::Searching { queued: false },
            notice: None,
        });
        use fm_core::search::{MatchClass, MatchScore, SearchChange, SearchMatch};
        let row = |name: &str, score: MatchScore| SearchMatch {
            path: root.join(name),
            name: OsString::from(name),
            display_name: name.to_string(),
            kind: fm_core::folder_size::EntryKind::File,
            size: Some(1),
            modified_sec: Some(1_700_000_000),
            archived: false,
            warning: None,
            score,
        };
        let first = row(
            "first-report.txt",
            MatchScore {
                class: MatchClass::Substring,
                edits: 0,
                gaps: 0,
                start: 6,
            },
        );
        let second = row(
            "second-report.txt",
            MatchScore {
                class: MatchClass::Substring,
                edits: 0,
                gaps: 0,
                start: 7,
            },
        );
        let exact = row(
            "report",
            MatchScore {
                class: MatchClass::ExactName,
                edits: 0,
                gaps: 0,
                start: 0,
            },
        );
        page.apply_changes(&[
            SearchChange::Insert {
                index: 0,
                row: first,
            },
            SearchChange::Insert {
                index: 1,
                row: second.clone(),
            },
        ]);
        page.selection_for_tests().set_selected(1);
        assert_eq!(page.row_paths_for_tests()[1], second.path);
        page.apply_changes(&[SearchChange::Insert {
            index: 0,
            row: exact.clone(),
        }]);
        assert_eq!(
            page.selection_for_tests().selected(),
            2,
            "the selection moved with its native path"
        );
        assert_eq!(page.row_paths_for_tests()[2], second.path);
        page.apply_changes(&[SearchChange::Remove {
            index: 0,
            path: exact.path,
        }]);
        assert_eq!(
            page.selection_for_tests().selected(),
            1,
            "removing a row above the selection keeps the same path"
        );
        assert_eq!(page.row_paths_for_tests()[1], second.path);
        assert!(page.selection_for_tests().selected_item().is_some());
        assert_eq!(page.row_score_for_tests(1), Some(second.score));
    }

    #[test]
    fn an_archive_that_changes_on_disk_stops_its_search() {
        use fm_core::archive::{ArchiveKind, CreateOptions, ReadOptions, create};

        let scratch = search_scratch("archive-changed");
        let source = scratch.root.join("source");
        write_fixture(&source.join("docs/report.txt"));
        let zip = scratch.root.join("a.zip");
        create(
            ArchiveKind::Zip,
            &[source.join("docs")],
            &source,
            &zip,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .expect("create the archive");
        let index = fm_core::archive::list(&zip, &ReadOptions::default(), &|| false)
            .expect("list the archive");
        let process = headless_search_process(&scratch);
        let key = crate::folder::archive::CacheKey::for_path(&zip).expect("archive key");
        process.archive_cache().insert(key, Arc::new(index));
        let window = process.seed_window(zip.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(view.root, zip);
        assert_eq!(view.rows, 1, "{view:?}");

        std::fs::write(&zip, b"changed on disk").expect("change the archive");
        process.search_root_event_for_tests(window);
        wait_for_root_revocation(&process, window);
    }

    #[test]
    fn real_archive_search_finds_a_nested_entry() {
        let scratch = search_scratch("gtk-archive");
        let config = scratch.root.join("xdg-config");
        let state = scratch.root.join("xdg-state");
        let data = scratch.root.join("xdg-data");
        let cache = scratch.root.join("xdg-cache");
        for folder in [&config, &state, &data, &cache] {
            std::fs::create_dir_all(folder).expect("scratch XDG folder");
        }
        let executable = std::env::current_exe().expect("the test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::real_archive_search_finds_a_nested_entry_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("GIMBAL_P2BJ_SCRATCH", &scratch.root)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("the archive search regression process");
        assert!(
            output.status.success(),
            "the real archive search regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_archive_search_finds_a_nested_entry_inner() {
        use fm_core::archive::{ArchiveKind, CreateOptions, ReadOptions, create};

        let _guard = gtk_test_lock();
        gtk::init().expect("the archive search regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let context = glib::MainContext::default();
        let root = std::env::var_os("GIMBAL_P2BJ_SCRATCH")
            .map(PathBuf::from)
            .expect("the outer test passes its scratch folder");
        let tree = root.join("tree");
        write_fixture(&tree.join("docs/2024/report.txt"));
        write_fixture(&tree.join("docs/README.txt"));
        write_fixture(&tree.join("README.md"));
        let zip = root.join("sample.zip");
        create(
            ArchiveKind::Zip,
            &[tree.join("docs"), tree.join("README.md")],
            &tree,
            &zip,
            CreateOptions::default(),
            &|| false,
            &mut |_| {},
        )
        .expect("create the search zip");
        let index = fm_core::archive::list(&zip, &ReadOptions::default(), &|| false)
            .expect("list the search zip");

        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.SearchArchiveWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let scratch = SearchScratch { root: root.clone() };
        let process = gtk_search_process(&scratch, &application, runtime);
        let key = crate::folder::archive::CacheKey::for_path(&zip).expect("the zip key");
        process.archive_cache().insert(key, Arc::new(index));
        let window = seed_gtk_window(&process, zip.clone());
        let ui = process.window(window).expect("real window");
        ui.window().present();
        assert!(
            ui.header().search_icon_sensitive_for_tests(),
            "the archive tab's search button is enabled"
        );

        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new(
                "search.open",
                vec![("query".to_string(), "report".to_string())],
            ),
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut view = None;
        while std::time::Instant::now() < deadline {
            context.iteration(false);
            view = process.search_view_for_tests(window);
            let count = ui.content().search_page().store_count_for_tests();
            if view.as_ref().is_some_and(|view| {
                matches!(
                    view.phase,
                    crate::search::SearchPhase::Complete | crate::search::SearchPhase::Partial(_)
                ) && count >= 1
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let view = view.expect("the archive search started");
        assert_eq!(view.root, zip);
        assert_eq!(view.query, "report");
        let page = ui.content().search_page();
        let mut rows = page.row_texts_for_tests();
        rows.sort();
        assert_eq!(
            rows,
            vec![("report.txt".to_string(), "docs/2024".to_string())],
            "{view:?}"
        );
        assert!(
            page.list_mapped_for_tests(),
            "the archive result list was never mapped"
        );

        ui.window().close();
        let _ = std::fs::remove_file(&zip);
        let _ = std::fs::remove_dir_all(&tree);
    }

    #[test]
    fn real_title_bar_modes_build_the_promised_window() {
        let executable = std::env::current_exe().expect("the test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::real_title_bar_modes_build_the_promised_window_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned title-bar widget regression process");
        assert!(
            output.status.success(),
            "the real title-bar widget regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_title_bar_modes_build_the_promised_window_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the title-bar regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let context = glib::MainContext::default();
        let scratch = search_scratch("title-bar");
        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.TitleBarWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let process = gtk_search_process(
            &scratch,
            &application,
            Rc::new(crate::search::SearchRuntime::production()),
        );
        let can_draw = crate::frame::compositor_draws_title_bars();

        // "Desktop's" on a compositor with the KDE server-decoration protocol
        // builds a plain GTK window with no CSD. Everywhere else it falls back
        // to the libadwaita window and Gimbal's own buttons.
        process.config.borrow_mut().config_mut().look.title_bar = TitleBarMode::Desktop;
        let desktop_id = seed_gtk_window(&process, scratch.root.join("home"));
        let desktop = process.window(desktop_id).expect("desktop window");
        desktop.present();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !desktop.window().is_realized() {
            context.iteration(false);
            assert!(
                std::time::Instant::now() < deadline,
                "the desktop-mode window never realized"
            );
        }
        let desktop_is_adw = desktop
            .window()
            .downcast_ref::<adw::ApplicationWindow>()
            .is_some();
        let desktop_csd =
            crate::frame::gtk_client_decorated(desktop.window().upcast_ref::<gtk::Window>());
        if can_draw {
            assert!(
                !desktop_is_adw,
                "Desktop's must build a plain GTK window where the compositor draws bars"
            );
            assert!(
                !desktop_csd,
                "Mango's server decoration must leave the window without csd"
            );
            assert!(
                !desktop.shows_gimbal_window_buttons(),
                "the compositor's bar means no Gimbal window buttons"
            );
        } else {
            assert!(
                desktop_is_adw,
                "without the protocol Desktop's falls back to Gimbal's window"
            );
            assert!(
                desktop.shows_gimbal_window_buttons(),
                "the fallback keeps Gimbal's own buttons"
            );
        }

        // "Gimbal's" is always the libadwaita window, whose CSD carries the
        // header and P2ax's buttons.
        process.config.borrow_mut().config_mut().look.title_bar = TitleBarMode::Gimbal;
        let gimbal_id = seed_gtk_window(&process, scratch.root.join("home"));
        let gimbal = process.window(gimbal_id).expect("gimbal window");
        gimbal.present();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !gimbal.window().is_realized() {
            context.iteration(false);
            assert!(
                std::time::Instant::now() < deadline,
                "the Gimbal-mode window never realized"
            );
        }
        assert!(
            gimbal
                .window()
                .downcast_ref::<adw::ApplicationWindow>()
                .is_some(),
            "Gimbal's must stay the libadwaita window"
        );
        assert!(
            crate::frame::gtk_client_decorated(gimbal.window().upcast_ref::<gtk::Window>()),
            "the libadwaita window is client-decorated"
        );
        assert!(
            gimbal.shows_gimbal_window_buttons(),
            "Gimbal's own window buttons stay"
        );

        desktop.window().destroy();
        gimbal.window().destroy();
    }

    #[test]
    fn real_sidebar_mount_menu_pending_cancel_and_live_refresh() {
        let executable = std::env::current_exe().expect("the test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::real_sidebar_mount_menu_pending_cancel_and_live_refresh_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned sidebar widget regression process");
        assert!(
            output.status.success(),
            "the real sidebar widget regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_sidebar_mount_menu_pending_cancel_and_live_refresh_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the sidebar regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let context = glib::MainContext::default();
        let scratch = search_scratch("gtk-mount");

        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.MountWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let process = gtk_search_process(&scratch, &application, runtime);

        // Injected inventory: one unmounted local volume, one already mounted
        // camera and the main root. No GIO backend is constructed.
        let backend = Rc::new(crate::volumes::tests::FakeBackend::default());
        let usb_object = backend.add_volume("/dev/sdb1", "USB");
        let camera_object = backend.add_volume("/dev/sdc1", "Camera");
        let second_object = backend.add_volume("/dev/sdd1", "Second");
        backend.add_unmountable_volume(None, "Locked");
        backend.set_mounted(camera_object, "/media/camera");
        backend.add_plain_mount("/", "Root");
        let volumes = crate::volumes::Volumes::new(backend.clone());
        volumes.refresh_for_tests();
        process.install_volumes_for_tests(volumes.clone());

        let window = seed_gtk_window(&process, scratch.root.join("home"));
        let ui = process.window(window).expect("real window");
        ui.window().present();
        let sidebar = ui.sidebar_for_tests();

        let usb = volumes
            .entries()
            .into_iter()
            .find(|entry| entry.label() == "USB")
            .expect("USB row");
        let camera = volumes
            .entries()
            .into_iter()
            .find(|entry| entry.label() == "Camera")
            .expect("Camera row");
        let locked = volumes
            .entries()
            .into_iter()
            .find(|entry| entry.label() == "Locked")
            .expect("Locked row");
        let second = volumes
            .entries()
            .into_iter()
            .find(|entry| entry.label() == "Second")
            .expect("Second row");
        assert_eq!(sidebar.device_ids_for_tests().len(), 4);

        let locked_snapshot = sidebar
            .device_snapshot_for_tests(locked.id().as_str())
            .expect("Locked widget row");
        assert_eq!(locked_snapshot.1, "Not mounted");
        assert!(!locked_snapshot.2);
        let (_popover, locked_mount) = sidebar
            .build_mount_menu_for_tests(locked.id().as_str())
            .expect("menu for the ineligible row");
        assert!(
            locked_mount.is_none(),
            "an ineligible volume offers no Mount item"
        );

        let snapshot = sidebar
            .device_snapshot_for_tests(usb.id().as_str())
            .expect("USB widget row");
        assert_eq!(snapshot.0, "USB");
        assert_eq!(snapshot.1, "Not mounted");
        assert!(!snapshot.2, "an unmounted row has no fake drive bar");
        assert!(!snapshot.3, "no Cancel before a request exists");

        let camera_snapshot = sidebar
            .device_snapshot_for_tests(camera.id().as_str())
            .expect("Camera widget row");
        assert!(
            camera_snapshot.2,
            "the mounted row shows its real usage bar: {camera_snapshot:?}"
        );

        // A mounted row's real context menu offers the reviewed actions. The
        // pending row swaps them for Cancel, and success returns it to the
        // unmounted state with no bar.
        let menu_labels = |buttons: &[gtk::Button]| -> Vec<String> {
            buttons
                .iter()
                .filter_map(|button| {
                    button
                        .child()
                        .and_then(|child| child.downcast::<gtk::Label>().ok())
                        .map(|label| label.text().to_string())
                })
                .collect()
        };
        let (_menu, buttons) = sidebar
            .build_mounted_menu_for_tests(camera.id().as_str())
            .expect("the mounted Camera row has a menu");
        assert!(menu_labels(&buttons).contains(&"Unmount".to_string()));
        assert!(menu_labels(&buttons).contains(&"Eject".to_string()));
        let unmount = buttons
            .iter()
            .find(|button| {
                button
                    .child()
                    .and_then(|child| child.downcast::<gtk::Label>().ok())
                    .is_some_and(|label| label.text() == "Unmount")
            })
            .expect("Unmount follows can_unmount");
        unmount.emit_clicked();
        let pending_unmount = sidebar
            .device_snapshot_for_tests(camera.id().as_str())
            .expect("Camera widget row");
        assert_eq!(pending_unmount.1, "Unmounting…");
        assert!(!pending_unmount.2);
        assert!(pending_unmount.3, "the pending row offers Cancel");
        let (_menu, pending_buttons) = sidebar
            .build_mounted_menu_for_tests(camera.id().as_str())
            .expect("the pending mounted row has a menu");
        assert!(
            menu_labels(&pending_buttons)
                .iter()
                .any(|label| label == "Cancel"),
            "the pending menu offers Cancel instead of Unmount/Eject"
        );

        backend.set_unmounted(camera_object);
        backend.complete_removal(camera.id(), Ok(()));
        volumes.refresh_for_tests();
        let unmounted = sidebar
            .device_snapshot_for_tests(camera.id().as_str())
            .expect("Camera widget row");
        assert_eq!(unmounted.1, "Not mounted");
        assert!(!unmounted.2, "success removes the usage bar");

        // The real context-menu button carries the opaque volume id into the
        // one registry command. No second runner is involved.
        let (_popover, mount) = sidebar
            .build_mount_menu_for_tests(usb.id().as_str())
            .expect("menu for the USB row");
        let mount = mount.expect("an eligible volume offers Mount");
        mount.emit_clicked();
        assert_eq!(backend.mount_calls(), 1);
        let pending = sidebar
            .device_snapshot_for_tests(usb.id().as_str())
            .expect("USB widget row");
        assert_eq!(pending.1, "Mounting…");
        assert!(!pending.2);
        assert!(pending.3, "the pending row has an accessible Cancel");

        // Every window's menu now refuses a duplicate for this volume.
        let (_popover, duplicate) = sidebar
            .build_mount_menu_for_tests(usb.id().as_str())
            .expect("menu for the pending row");
        assert!(duplicate.is_none(), "no second Mount action while pending");

        let cancel = sidebar
            .cancel_button_for_tests(usb.id().as_str())
            .expect("pending Cancel");
        assert!(cancel.get_visible());
        cancel.emit_clicked();
        let cancellable = backend
            .mount_cancellable(usb.id())
            .expect("the request's own cancellable");
        assert!(cancellable.is_cancelled());
        let cancelling = sidebar
            .device_snapshot_for_tests(usb.id().as_str())
            .expect("USB widget row");
        assert_eq!(cancelling.1, "Cancelling…");

        // Monitor arrival wins; the late callback is idempotent and the row
        // becomes a navigable mounted row with a real usage bar.
        backend.set_mounted(usb_object, "/media/usb");
        volumes.refresh_for_tests();
        let mounted = sidebar
            .device_snapshot_for_tests(usb.id().as_str())
            .expect("USB widget row");
        assert!(mounted.2, "the mounted row gained its usage bar");
        assert!(!mounted.3, "the pending Cancel control is gone");

        let main = sidebar.main_snapshot_for_tests();
        assert_eq!(main.0, "Root");
        assert!(main.2, "the main row uses the async usage path");

        // A late callback after monitor reconciliation cannot change state.
        backend.complete_mount(usb.id(), Ok(()));
        assert!(
            volumes
                .status_for(usb.id())
                .is_some_and(|status| status.is_mounted())
        );

        // A callback-before-monitor request stays visibly pending, then the
        // live inventory refresh turns this real row into a usage bar.
        let (_popover, second_mount) = sidebar
            .build_mount_menu_for_tests(second.id().as_str())
            .expect("menu for the Second row");
        second_mount.expect("Second is eligible").emit_clicked();
        backend.complete_mount(second.id(), Ok(()));
        let still_pending = sidebar
            .device_snapshot_for_tests(second.id().as_str())
            .expect("Second widget row");
        assert_eq!(
            still_pending.1, "Mounting…",
            "a callback without a live root is not mounted"
        );
        backend.set_mounted(second_object, "/media/second");
        volumes.refresh_for_tests();
        let second_mounted = sidebar
            .device_snapshot_for_tests(second.id().as_str())
            .expect("Second widget row");
        assert!(second_mounted.2, "monitor reconciliation completed the row");

        // Block every injected usage completion and flood monitor refreshes.
        // The query caps hold, the widget tree stays usable and unknown usage
        // remains honest rather than drawing a zero-full bar.
        backend.block_usage(true);
        for index in 0..8 {
            let object = backend.add_volume(&format!("/dev/sd{index}c1"), "Extra");
            backend.set_mounted(object, &format!("/media/extra-{index}"));
        }
        for _ in 0..20 {
            volumes.refresh_for_tests();
        }
        let (active, pending) = volumes.usage_counts();
        assert_eq!(active, 4, "the four-slot usage cap holds under a flood");
        assert!(pending <= 32, "the pending queue is bounded: {pending}");
        context.iteration(false);
        assert_eq!(ui.window().title().as_deref(), Some("Gimbal Files"));
        assert!(
            sidebar.device_ids_for_tests().len() >= 10,
            "the live sidebar still follows the enlarged inventory"
        );
    }

    #[test]
    fn real_sidebar_internal_drives_section_opens_hides_and_orders() {
        let executable = std::env::current_exe().expect("the test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::real_sidebar_internal_drives_section_opens_hides_and_orders_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned internal-drives widget regression process");
        assert!(
            output.status.success(),
            "the internal drives widget regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_sidebar_internal_drives_section_opens_hides_and_orders_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the internal drives regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let scratch = search_scratch("gtk-internal");
        let wd_blue = scratch.root.join("mnt/wd-blue");
        let nvme_storage = scratch.root.join("mnt/nvme-storage");
        std::fs::create_dir_all(&wd_blue).expect("wd-blue fixture");
        std::fs::create_dir_all(&nvme_storage).expect("nvme-storage fixture");
        std::fs::create_dir_all(scratch.root.join("home")).expect("home fixture");

        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.InternalDrivesTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let process = gtk_search_process(&scratch, &application, runtime);

        // An injected table in the shape of Kyle's machine, with no injected
        // mountinfo yet: no machine's disks leak into this test, and the
        // section starts hidden.
        let backend = Rc::new(crate::volumes::tests::FakeBackend::default());
        let volumes = crate::volumes::Volumes::new(backend.clone());
        process.install_volumes_for_tests(volumes.clone());
        let window = seed_gtk_window(&process, scratch.root.join("home"));
        let ui = process.window(window).expect("real window");
        ui.window().present();
        let sidebar = ui.sidebar_for_tests();

        assert!(
            !sidebar.internal_section_visible_for_tests(),
            "no rows means no section at all"
        );
        assert_eq!(
            sidebar.section_order_for_tests(),
            vec![
                ("Recent Directories".to_string(), true),
                ("Devices".to_string(), true),
                ("Internal Drives".to_string(), false),
                ("Remote".to_string(), true),
            ],
            "the hidden section still sits right after Devices and before Remote"
        );

        backend.set_internal_mountinfo(&format!(
            concat!(
                "1 0 0:37 /@ / rw,noatime - btrfs /dev/nvme1n1p2 rw,ssd\n",
                "2 1 0:37 /@home /home rw,noatime - btrfs /dev/nvme1n1p2 rw,ssd\n",
                "3 1 0:53 / {wd} rw,noatime - btrfs /dev/sda1 rw,ssd\n",
                "4 1 0:51 / {nvme} rw,noatime - btrfs /dev/nvme0n1p1 rw,ssd\n",
                "5 1 0:52 / {root}/tmp rw - tmpfs tmpfs rw\n",
            ),
            wd = wd_blue.display(),
            nvme = nvme_storage.display(),
            root = scratch.root.display(),
        ));
        backend.add_drive_label("/dev/sda1", "WD-Blue-SSD");
        volumes.refresh_for_tests();

        assert!(sidebar.internal_section_visible_for_tests());
        assert!(
            sidebar
                .section_order_for_tests()
                .iter()
                .all(|(_, visible)| *visible)
        );

        let rows = sidebar.internal_rows_for_tests();
        assert_eq!(
            rows.iter()
                .map(|(name, _, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["nvme-storage", "WD-Blue-SSD"],
            "folder name without a label, label with one, sorted by path"
        );
        assert_eq!(
            rows[1].1,
            format!("{} — /dev/sda1", wd_blue.display()),
            "the tooltip is the mount path and the device"
        );
        assert!(
            rows.iter().all(|(_, _, bar)| *bar),
            "usage bars come through the shared queue"
        );

        // The mounted menu, minus the two removal actions an fstab mount
        // cannot offer without root.
        let labels = |buttons: &[gtk::Button]| -> Vec<String> {
            buttons
                .iter()
                .filter_map(|button| {
                    button
                        .child()
                        .and_then(|child| child.downcast::<gtk::Label>().ok())
                        .map(|label| label.text().to_string())
                })
                .collect()
        };
        let buttons = sidebar
            .build_internal_menu_for_tests(0)
            .expect("the first internal row has a menu");
        assert_eq!(
            labels(&buttons),
            vec!["Open".to_string(), "Open in new tab".to_string()],
            "no Unmount and no Eject"
        );

        // Clicking Open navigates the window into the drive.
        buttons.first().expect("Open").emit_clicked();
        assert!(
            process.recent_dirs().contains(&nvme_storage),
            "the Open item ran nav.go for the mount path"
        );

        // The mount leaves the table: the list empties and the whole section
        // hides again, exactly like a machine that never had such mounts.
        backend.set_internal_mountinfo("1 0 0:37 /@ / rw,noatime - btrfs /dev/nvme1n1p2 rw,ssd\n");
        volumes.refresh_for_tests();
        assert!(sidebar.internal_rows_for_tests().is_empty());
        assert!(!sidebar.internal_section_visible_for_tests());
    }

    #[test]
    fn visible_rows_rank_exact_then_prefix_then_substring_then_fuzzy() {
        let scratch = search_scratch("ranked");
        let root = scratch.root.join("tree");
        write_fixture(&root.join("report"));
        write_fixture(&root.join("report.txt"));
        write_fixture(&root.join("reporting.txt"));
        write_fixture(&root.join("my-report.txt"));
        write_fixture(&root.join("reprot.txt"));
        let process = headless_search_process(&scratch);
        let window = process.seed_window(root.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(view.rows, 5);
        assert_eq!(view.total_matches, 5);
        assert!(!view.truncated);
        assert_eq!(
            process.search_result_paths_for_tests(window),
            vec![
                root.join("report"),
                root.join("report.txt"),
                root.join("reporting.txt"),
                root.join("my-report.txt"),
                root.join("reprot.txt"),
            ]
        );
    }

    #[test]
    fn a_late_exact_match_replaces_early_fuzzy_rows_and_reports_truncation() {
        let scratch = search_scratch("late-exact");
        let root = scratch.root.join("tree");
        for index in 0..20 {
            write_fixture(&root.join(format!("reprot-{index}.txt")));
        }
        write_fixture(&root.join("report"));
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        runtime.set_limits_for_tests(fm_core::search::SearchLimits {
            max_results: 2,
            ..fm_core::search::SearchLimits::default()
        });
        let process = headless_search_process_with(&scratch, runtime);
        let window = process.seed_window(root.clone());
        start_search(&process, window, "report");
        let view = wait_for_search(&process, window);
        assert_eq!(view.rows, 2, "only the best two rows are retained");
        assert_eq!(view.total_matches, 21);
        assert!(view.truncated);
        assert!(
            matches!(
                view.phase,
                crate::search::SearchPhase::Partial(ref reasons)
                    if reasons.contains(&fm_core::search::PartialReason::ResultLimit)
            ),
            "{view:?}"
        );
        let paths = process.search_result_paths_for_tests(window);
        assert_eq!(paths[0], root.join("report"), "the late exact name wins");
        assert!(
            paths[1]
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("reprot-")),
            "the best fuzzy row remains: {paths:?}"
        );
        let status = crate::search::status_text(&view);
        assert!(status.contains("2 best of 21 matches"), "{status}");
        assert!(status.contains("result limit"), "{status}");
    }

    #[test]
    fn a_recent_change_survives_quit() {
        let scratch = search_scratch("recent-quit");
        let executable = std::env::current_exe().expect("the test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::a_recent_change_survives_quit_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("GIMBAL_P2Q_QUIT_ROOT", &scratch.root)
            .output()
            .expect("the owned quit process");
        assert!(
            output.status.success(),
            "the quit save regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let home = scratch.root.join("home");
        let path = scratch.root.join("state/session.toml");
        let (loaded, problems) = session::load(&path, &home, Path::is_dir);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(loaded.recent_dirs, vec![scratch.root.join("visited")]);
    }

    #[test]
    #[ignore = "runs in its own process so quit's global shutdown cannot affect other tests"]
    fn a_recent_change_survives_quit_inner() {
        let root = PathBuf::from(
            std::env::var_os("GIMBAL_P2Q_QUIT_ROOT").expect("the parent sets the fixture root"),
        );
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("fixture home");
        let visited = root.join("visited");
        std::fs::create_dir_all(&visited).expect("fixture folder");

        let process = Process::headless_with_session(
            root.join("config.toml"),
            home,
            Rc::new(NoClipboard),
            root.join("state/session.toml"),
        );
        process.restore_session();
        let window = process.workspace.borrow().windows[0].id;
        process.nav_go_path(window, visited);
        process.request_quit();
    }

    #[test]
    fn navigating_in_one_window_updates_every_sidebar_recent_list() {
        let executable = std::env::current_exe().expect("the test executable");
        let scratch = search_scratch("recent-sidebars");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::navigating_in_one_window_updates_every_sidebar_recent_list_inner",
                "--ignored",
                "--nocapture",
            ])
            .env("GIMBAL_P2Q_SIDEBAR_ROOT", &scratch.root)
            .output()
            .expect("the owned sidebar process");
        assert!(
            output.status.success(),
            "the sidebar regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process because gtk::init owns the default main context"]
    fn navigating_in_one_window_updates_every_sidebar_recent_list_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the sidebar regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let root = PathBuf::from(
            std::env::var_os("GIMBAL_P2Q_SIDEBAR_ROOT").expect("the parent sets the fixture root"),
        );
        let one = root.join("one");
        let two = root.join("two");
        let start_a = root.join("start-a");
        let start_b = root.join("start-b");
        for folder in [&one, &two, &start_a, &start_b] {
            std::fs::create_dir_all(folder).expect("fixture folder");
        }
        std::fs::create_dir_all(root.join("home")).expect("fixture home");

        let scratch = SearchScratch { root: root.clone() };
        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.RecentSidebarTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let process = gtk_search_process(&scratch, &application, runtime);
        let a = seed_gtk_window(&process, start_a);
        let b = seed_gtk_window(&process, start_b);

        let sidebar_a = process
            .window(a)
            .expect("window A")
            .sidebar_for_tests()
            .clone();
        let sidebar_b = process
            .window(b)
            .expect("window B")
            .sidebar_for_tests()
            .clone();
        assert!(sidebar_a.recent_rows_for_tests().is_empty());
        assert!(sidebar_b.recent_rows_for_tests().is_empty());

        process.nav_go_path(a, one.clone());
        process.nav_go_path(a, two.clone());
        process.nav_go_path(a, one.clone());

        let expected = vec![
            ("one".to_string(), Some(one.display().to_string())),
            ("two".to_string(), Some(two.display().to_string())),
        ];
        assert_eq!(sidebar_a.recent_rows_for_tests(), expected);
        assert_eq!(
            sidebar_b.recent_rows_for_tests(),
            expected,
            "the other window's sidebar follows the shared list"
        );

        // Rendering a remembered but currently unavailable folder probes
        // nothing and keeps the row for a removable drive.
        let missing = root.join("not-mounted");
        sidebar_b.set_recent(std::slice::from_ref(&missing));
        assert_eq!(
            sidebar_b.recent_rows_for_tests(),
            vec![(
                "not-mounted".to_string(),
                Some(missing.display().to_string())
            )]
        );
        let before = process.windows_snapshot();
        let recent = process.recent_dirs();
        process.open_recent_folder(b, missing);
        assert_eq!(process.windows_snapshot(), before);
        assert_eq!(process.recent_dirs(), recent);
    }
    fn write_sized(path: &Path, size: usize) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture parent");
        }
        std::fs::write(path, vec![b'x'; size]).expect("fixture");
    }

    fn added_tab(events: &[Event]) -> TabId {
        events
            .iter()
            .find_map(|event| match event {
                Event::TabAdded { tab, .. } => Some(*tab),
                _ => None,
            })
            .expect("the tab that was just added")
    }

    fn wait_for_names(
        process: &Rc<Process>,
        ui: &Rc<WindowUi>,
        context: &glib::MainContext,
        window: WindowId,
        tab: TabId,
        expected: &[&str],
    ) {
        process.focus_tab(window, tab);
        let expected: Vec<OsString> = expected.iter().map(OsString::from).collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut last = Vec::new();
        while std::time::Instant::now() < deadline {
            context.iteration(false);
            last = ui.content().listed_names();
            if last == expected {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("tile {tab:?} never showed {expected:?}; it showed {last:?}");
    }

    /// P2r item 3 in its own process: the real Settings command re-sorts both
    /// tiles on the focused folder, leaves another folder alone, and a global
    /// change touches every tile but keeps the folder override.
    #[test]
    fn real_split_view_keeps_per_folder_sort_through_dispatch() {
        let executable = std::env::current_exe().expect("the test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::real_split_view_keeps_per_folder_sort_through_dispatch_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned sort widget process");
        assert!(
            output.status.success(),
            "the split sort regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_split_view_keeps_per_folder_sort_through_dispatch_inner() {
        let _guard = gtk_test_lock();
        gtk::init().expect("the sort regression needs a GTK display");
        adw::init().expect("libadwaita init");

        let context = glib::MainContext::default();
        let scratch = search_scratch("gtk-sort-split");
        let downloads = scratch.root.join("downloads");
        let documents = scratch.root.join("documents");
        for (name, size) in [("a.txt", 10), ("b.txt", 30), ("c.txt", 20)] {
            write_sized(&downloads.join(name), size);
            write_sized(&documents.join(name), size);
        }
        let config_text = format!(
            r#"[sort]
by = "size"
order = "descending"
folders-first = true

[[sort.folder]]
path = "{}"
by = "name"
order = "descending"
"#,
            downloads.display()
        );
        std::fs::write(scratch.root.join("config.toml"), config_text).expect("sort config");

        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.SortSplitTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let process = gtk_search_process(&scratch, &application, runtime);
        let window = seed_gtk_window(&process, downloads.clone());
        let ui = process.window(window).expect("real window");
        let first = process.window_snapshot(window).expect("window").focused_tab;

        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace
                .tab_new(Some(downloads.clone()))
                .expect("second Downloads tab")
        };
        let second = added_tab(&events);
        process.apply_events(&events);
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            workspace
                .tab_new(Some(documents.clone()))
                .expect("Documents tab")
        };
        let third = added_tab(&events);
        process.apply_events(&events);
        let events = {
            let mut workspace = process.workspace.borrow_mut();
            let mut events = workspace.pill_ctrl_click(0).expect("select first");
            events.extend(workspace.pill_ctrl_click(1).expect("select second"));
            events.extend(workspace.pill_ctrl_click(2).expect("select third"));
            events.extend(workspace.group_split().expect("split all three tabs"));
            events
        };
        process.apply_events(&events);
        assert!(
            process
                .window_snapshot(window)
                .expect("window")
                .groups
                .values()
                .any(fm_core::workspace::Group::is_split)
        );

        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            first,
            &["c.txt", "b.txt", "a.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            second,
            &["c.txt", "b.txt", "a.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            third,
            &["b.txt", "c.txt", "a.txt"],
        );

        process.focus_tab(window, first);
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new(
                "view.set-sort",
                vec![
                    ("by".to_string(), "name".to_string()),
                    ("order".to_string(), "ascending".to_string()),
                    ("scope".to_string(), "folder".to_string()),
                ],
            ),
        );
        let config = process.config.borrow().config().clone();
        assert_eq!(
            config.sort_for(&downloads),
            fm_core::config::SortRule {
                by: fm_core::config::SortBy::Name,
                order: fm_core::config::SortOrder::Ascending,
                folders_first: true,
            }
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            first,
            &["a.txt", "b.txt", "c.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            second,
            &["a.txt", "b.txt", "c.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            third,
            &["b.txt", "c.txt", "a.txt"],
        );

        process.focus_tab(window, first);
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new(
                "view.set-sort",
                vec![
                    ("by".to_string(), "size".to_string()),
                    ("order".to_string(), "ascending".to_string()),
                    ("scope".to_string(), "global".to_string()),
                ],
            ),
        );
        let config = process.config.borrow().config().clone();
        assert_eq!(
            config.sort_for(&downloads),
            fm_core::config::SortRule {
                by: fm_core::config::SortBy::Name,
                order: fm_core::config::SortOrder::Ascending,
                folders_first: true,
            },
            "a global change keeps the Downloads override"
        );
        assert_eq!(
            (
                config.sort_for(&documents).by,
                config.sort_for(&documents).order
            ),
            (
                fm_core::config::SortBy::Size,
                fm_core::config::SortOrder::Ascending
            ),
            "Documents has no override and follows the global change"
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            first,
            &["a.txt", "b.txt", "c.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            second,
            &["a.txt", "b.txt", "c.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            third,
            &["a.txt", "c.txt", "b.txt"],
        );

        // Clearing the focused folder's override re-sorts both of its tiles
        // back to the global rule, leaving the other folder alone.
        process.focus_tab(window, first);
        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new("view.clear-folder-sort", Vec::new()),
        );
        let config = process.config.borrow().config().clone();
        assert!(!config.has_folder_sort(&downloads));
        assert_eq!(config.sort_for(&downloads), config.sort.global());
        assert_eq!(
            (config.sort.global().by, config.sort.global().order),
            (
                fm_core::config::SortBy::Size,
                fm_core::config::SortOrder::Ascending
            ),
            "clearing the folder rule must not change the global rule"
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            first,
            &["a.txt", "c.txt", "b.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            second,
            &["a.txt", "c.txt", "b.txt"],
        );
        wait_for_names(
            &process,
            &ui,
            &context,
            window,
            third,
            &["a.txt", "c.txt", "b.txt"],
        );
    }

    /// A rubber-band result from a split tile goes through the same focus and
    /// selection path as a click: the source tile receives the selection and
    /// focus, while the sibling's selection is untouched.
    #[test]
    fn a_split_tile_drag_bridge_focuses_the_source_and_leaves_its_sibling_alone() {
        let scratch = search_scratch("rubber-bridge");
        let process = Process::headless(
            scratch.root.join("config.toml"),
            scratch.root.join("home"),
            Rc::new(NoClipboard),
        );
        let window = process.seed_window(scratch.root.join("home"));
        let (group, source, sibling) = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_new(Some(scratch.root.join("one"))).unwrap();
            workspace.tab_new(Some(scratch.root.join("two"))).unwrap();
            workspace.pill_ctrl_click(0).unwrap();
            workspace.pill_ctrl_click(1).unwrap();
            workspace.group_split().unwrap();
            let window = workspace.focused().unwrap();
            let group = window.pills[0];
            let tabs: Vec<TabId> = window.groups[&group]
                .tabs
                .iter()
                .map(|tab| tab.id)
                .collect();
            (group, tabs[0], tabs[1])
        };
        {
            let mut workspace = process.workspace.borrow_mut();
            workspace.focus_tab(sibling).unwrap();
            workspace.file_click(OsString::from("keep")).unwrap();
            workspace.focus_tab(source).unwrap();
            workspace.file_click(OsString::from("old")).unwrap();
            workspace.focus_tab(sibling).unwrap();
        }

        process.selection_drag_tab(
            window,
            source,
            &[OsString::from("a"), OsString::from("b")],
            false,
            false,
        );

        let window = process.window_snapshot(window).expect("window");
        assert_eq!(window.focused_tab, source);
        assert_eq!(
            window.groups[&group].tab(source).unwrap().selection.names,
            BTreeSet::from([OsString::from("a"), OsString::from("b")])
        );
        assert_eq!(
            window.groups[&group].tab(sibling).unwrap().selection.names,
            BTreeSet::from([OsString::from("keep")]),
            "the sibling tile keeps its own selection"
        );
    }

    /// Hiding names through the real command removes every hidden name from
    /// every tab's model selection, so Delete, Cut or Move can never act on a
    /// file the user cannot see. Showing them again changes no selection.
    #[test]
    fn toggling_hidden_files_drops_hidden_names_from_every_selection() {
        let scratch = search_scratch("hidden-bridge");
        let process = Process::headless(
            scratch.root.join("config.toml"),
            scratch.root.join("home"),
            Rc::new(NoClipboard),
        );
        let window = process.seed_window(scratch.root.join("home"));
        let (home_tab, other_tab) = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_new(Some(scratch.root.join("other"))).unwrap();
            let window = workspace.focused().unwrap();
            let tabs: Vec<TabId> = window
                .groups
                .values()
                .flat_map(|group| group.tabs.iter().map(|tab| tab.id))
                .collect();
            (tabs[0], tabs[1])
        };
        for tab in [home_tab, other_tab] {
            let mut workspace = process.workspace.borrow_mut();
            workspace.focus_tab(tab).unwrap();
            workspace.file_click(OsString::from("visible.txt")).unwrap();
            workspace
                .file_ctrl_click(OsString::from(".hidden-file"))
                .unwrap();
        }

        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new("view.toggle-hidden", Vec::new()),
        );
        assert!(process.show_hidden(), "the flip shows hidden names");
        let snapshot = process.window_snapshot(window).expect("window");
        for tab in [home_tab, other_tab] {
            assert_eq!(
                snapshot.tab(tab).unwrap().selection.names,
                BTreeSet::from([
                    OsString::from("visible.txt"),
                    OsString::from(".hidden-file")
                ]),
                "showing hidden names changes no selection"
            );
        }

        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new("view.toggle-hidden", Vec::new()),
        );
        assert!(!process.show_hidden(), "the second flip hides them again");
        let snapshot = process.window_snapshot(window).expect("window");
        for tab in [home_tab, other_tab] {
            let selection = &snapshot.tab(tab).unwrap().selection;
            assert_eq!(
                selection.names,
                BTreeSet::from([OsString::from("visible.txt")]),
                "the hidden name left the selection when it stopped being visible"
            );
            assert_eq!(
                selection.focused, None,
                "the Ctrl-click focus was the hidden name, and nothing replaces it"
            );
            assert_eq!(
                selection.anchor,
                Some(OsString::from("visible.txt")),
                "the visible anchor is untouched"
            );
        }
        let text = std::fs::read_to_string(scratch.root.join("config.toml")).expect("config");
        assert!(text.contains("[view]\nshow_hidden = false"), "{text}");
    }

    /// A restored selection naming a hidden item (saved while hidden files were
    /// shown, then the setting changed between runs) is cleaned at startup
    /// when hidden files are off, and left alone when they are on.
    #[test]
    fn a_restored_selection_loses_hidden_names_when_hidden_files_are_off() {
        let scratch = search_scratch("hidden-restore");
        let process = Process::headless(
            scratch.root.join("config.toml"),
            scratch.root.join("home"),
            Rc::new(NoClipboard),
        );
        let window = process.seed_window(scratch.root.join("home"));
        let select_both = || {
            let mut workspace = process.workspace.borrow_mut();
            workspace.file_click(OsString::from("visible.txt")).unwrap();
            workspace
                .file_ctrl_click(OsString::from(".hidden-file"))
                .unwrap();
        };
        let names = || {
            let snapshot = process.window_snapshot(window).expect("window");
            snapshot
                .tab(snapshot.focused_tab)
                .expect("tab")
                .selection
                .names
                .clone()
        };

        assert!(!process.show_hidden(), "hidden files are off by default");
        select_both();
        process.drop_restored_hidden_selection();
        assert_eq!(names(), BTreeSet::from([OsString::from("visible.txt")]));

        process.dispatch_for_window(
            window,
            Caller::Ui,
            Invocation::new(
                "view.set-hidden",
                vec![("enabled".to_string(), "true".to_string())],
            ),
        );
        assert!(process.show_hidden());
        select_both();
        process.drop_restored_hidden_selection();
        assert_eq!(
            names(),
            BTreeSet::from([
                OsString::from("visible.txt"),
                OsString::from(".hidden-file")
            ]),
            "with hidden files shown, a hidden name is visible and stays selected"
        );
    }

    /// The split tile menu focuses the pill it came from and dispatches the
    /// no-argument command through the real `UiHandler`. A standalone tab is
    /// refused and leaves the workspace alone.
    #[test]
    fn the_open_in_own_tab_command_targets_the_clicked_split_tile() {
        use fm_core::command::{Caller, Invocation, Outcome};

        let scratch = search_scratch("own-tab");
        let process = Process::headless(
            scratch.root.join("config.toml"),
            scratch.root.join("home"),
            Rc::new(NoClipboard),
        );
        let window = process.seed_window(scratch.root.join("home"));
        let (source_group, target, other) = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.tab_new(Some(scratch.root.join("one"))).unwrap();
            workspace.tab_new(Some(scratch.root.join("two"))).unwrap();
            workspace.pill_ctrl_click(0).unwrap();
            workspace.pill_ctrl_click(1).unwrap();
            workspace.group_split().unwrap();
            let window = workspace.focused().unwrap();
            let group = window.pills[0];
            let tiles: Vec<TabId> = window.groups[&group]
                .tabs
                .iter()
                .map(|tab| tab.id)
                .collect();
            (group, tiles[1], tiles[0])
        };
        let source_group_before = {
            let mut workspace = process.workspace.borrow_mut();
            workspace.focus_tab(target).unwrap();
            workspace.file_click(OsString::from("copied.txt")).unwrap();
            workspace.focus_tab(other).unwrap();
            workspace.focused().unwrap().groups[&source_group].clone()
        };

        process.focus_tab_and_dispatch(
            window,
            target,
            Invocation::new("tab.open-in-own-tab", Vec::new()),
        );

        let window_snapshot = process.window_snapshot(window).expect("window");
        let source_position = window_snapshot
            .pill_index(source_group)
            .expect("source pill");
        let new_group = window_snapshot.pills[source_position + 1];
        assert_ne!(new_group, source_group);
        assert_eq!(
            window_snapshot.focused_tab,
            window_snapshot.groups[&new_group].tabs[0].id
        );
        assert_eq!(
            window_snapshot.groups[&new_group].tabs[0].selection.names,
            BTreeSet::from([OsString::from("copied.txt")])
        );
        assert_eq!(
            window_snapshot.groups[&source_group], source_group_before,
            "the clicked tile stays in the split unchanged"
        );

        // A standalone tab is refused through the same handler path.
        let (events, _standalone) = {
            let mut workspace = process.workspace.borrow_mut();
            let events = workspace
                .tab_new(Some(scratch.root.join("standalone")))
                .expect("standalone tab");
            let id = workspace.focused().unwrap().focused_tab;
            (events, id)
        };
        process.apply_events(&events);
        let before = process.workspace.borrow().clone();
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new("tab.open-in-own-tab", Vec::new()),
        );
        assert!(
            matches!(outcome, Outcome::Failed(ref message) if message.contains("not split")),
            "{outcome:?}"
        );
        assert_eq!(*process.workspace.borrow(), before);

        // Registry validation refuses an argument before the handler runs.
        let outcome = process.dispatch_with_outcome(
            window,
            Caller::Ui,
            &Invocation::new(
                "tab.open-in-own-tab",
                vec![("index".to_string(), "0".to_string())],
            ),
        );
        assert!(matches!(outcome, Outcome::Error(_)), "{outcome:?}");
        assert_eq!(*process.workspace.borrow(), before);
    }

    /// Both administrator-tab commands are System commands handled with the
    /// other tab commands. They once stopped at the effect gate with "not
    /// implemented by this version", so the menu entry never mounted or
    /// prompted. A folder the user owns reaches open_admin_tab's own refusal.
    #[test]
    fn the_admin_tab_commands_reach_their_handlers() {
        use fm_core::command::{Caller, Invocation, Registry};

        let scratch = search_scratch("admin-route");
        let process = Process::headless(
            scratch.root.join("config.toml"),
            scratch.root.join("home"),
            Rc::new(NoClipboard),
        );
        let window = process.seed_window(scratch.root.join("home"));
        let dispatch = |name: &str, arguments: Vec<(String, String)>| {
            let mut handler = crate::commands::UiHandler {
                caller: Caller::Ui,
                window,
                process: Rc::downgrade(&process),
            };
            Registry::new().dispatch(Caller::Ui, &Invocation::new(name, arguments), &mut handler)
        };

        let owned = scratch.root.join("home").display().to_string();
        let opened = dispatch("tab.open-as-admin", vec![("path".to_string(), owned)]);
        assert_eq!(
            opened,
            Outcome::Failed(
                fm_core::admin::AdminFolderProblem::OwnedByUser
                    .message()
                    .to_string()
            )
        );
        assert_eq!(dispatch("tab.leave-admin", Vec::new()), Outcome::Done);
    }

    /// P2as live checks, driven in-process: two real windows, the real
    /// Keyboard Shortcuts dialog, its own buttons (`emit_clicked`) and the
    /// same `key_pressed` its capture controller calls. Every step is checked
    /// against the saved `config.toml` and each window's installed shortcut
    /// controller. No desktop input is injected.
    #[test]
    fn real_shortcut_editor_saves_and_reinstalls_in_every_window() {
        let executable = std::env::current_exe().expect("test executable");
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "app::tests::real_shortcut_editor_saves_and_reinstalls_in_every_window_inner",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the owned widget regression process");
        assert!(
            output.status.success(),
            "the shortcut editor widget regression failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "runs in its own process through the subprocess widget regression"]
    fn real_shortcut_editor_saves_and_reinstalls_in_every_window_inner() {
        use gtk::gdk::{Key, ModifierType as M};

        let _guard = gtk_test_lock();
        gtk::init().expect("the widget regression needs a GTK display");
        adw::init().expect("libadwaita init");
        let context = glib::MainContext::default();
        let settle = || {
            for _ in 0..20 {
                context.iteration(false);
            }
        };
        let has = |ui: &Rc<WindowUi>, key: Key, mods: M| {
            ui.hotkey_triggers_for_tests()
                .iter()
                .any(|trigger| gtk::accelerator_parse(trigger.as_str()) == Some((key, mods)))
        };

        let scratch = search_scratch("shortcut-editor");
        let config = scratch.root.join("config.toml");
        let hand_written = "# keep this comment: written by hand\n\
                            [hotkeys]\n\
                            \"<Control>1\" = { command = \"tab.focus\", index = 0 }\n\
                            \"<Control><Shift>j\" = \"nav.refresh\"\n";
        std::fs::write(&config, hand_written).expect("scratch config");
        let file = || std::fs::read_to_string(&config).expect("read scratch config");

        let application = adw::Application::builder()
            .application_id("org.gimbal.Files.ShortcutEditorWidgetTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(None::<&gio::Cancellable>)
            .expect("register the owned non-unique test application");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let process = gtk_search_process(&scratch, &application, runtime);
        let first = seed_gtk_window(&process, scratch.root.join("home"));
        let second = seed_gtk_window(&process, scratch.root.join("home"));
        let one = process.window(first).expect("first window");
        let two = process.window(second).expect("second window");
        one.window().present();
        settle();
        for ui in [&one, &two] {
            assert!(has(ui, Key::Left, M::ALT_MASK), "the default Alt+Left");
            assert!(has(ui, Key::j, M::CONTROL_MASK | M::SHIFT_MASK));
        }

        // 1. The dialog blocks the window's hotkeys while it is open.
        let driver = crate::hotkeys::testing::open(&one);
        settle();
        assert!(
            process.hotkeys_blocked(first),
            "hotkeys stay blocked behind the dialog"
        );
        assert!(
            !driver.press(Key::t, M::CONTROL_MASK),
            "a key with no row capturing is left alone"
        );

        // 2. Bind Back to Super+Left and Ctrl+Shift+B: saved, and live in both windows.
        driver.click("Back", "Add");
        settle();
        assert!(
            driver.press(Key::Super_L, M::SUPER_MASK),
            "a lone modifier keeps waiting"
        );
        assert!(driver.press(Key::Left, M::SUPER_MASK));
        driver.click("Back", "Add");
        settle();
        assert!(driver.press(Key::B, M::CONTROL_MASK | M::SHIFT_MASK));
        settle();
        let saved = file();
        assert!(saved.contains("<Super>Left\" = \"nav.back\""), "{saved}");
        assert!(
            saved.lines().any(|line| line.contains("b\" = \"nav.back\"")
                && line.contains("<Control>")
                && line.contains("<Shift>")),
            "{saved}"
        );
        driver.snapshot("1-bound");
        for ui in [&one, &two] {
            assert!(
                has(ui, Key::Left, M::SUPER_MASK),
                "Super+Left in every window"
            );
            assert!(
                has(ui, Key::b, M::CONTROL_MASK | M::SHIFT_MASK),
                "Ctrl+Shift+B in every window"
            );
        }

        // 3. Remove Alt+Left from Back: `""` in the file, gone from both windows.
        driver.remove_chip("Back", "<Alt>Left");
        settle();
        assert!(file().contains("\"<Alt>Left\" = \"\""), "{}", file());
        for ui in [&one, &two] {
            assert!(
                !has(ui, Key::Left, M::ALT_MASK),
                "Alt+Left removed in every window"
            );
        }

        // 4. Search finds Refresh with its hand-written key; capturing that key
        //    on Back names Refresh, and Replace moves the one entry.
        driver.search("refresh");
        assert!(driver.has_row("Refresh") && !driver.has_row("Back"));
        let refresh = driver.row_texts("Refresh");
        assert!(refresh.iter().any(|text| text == "F5"), "{refresh:?}");
        assert!(
            refresh.iter().any(|text| text == "<Control><Shift>j"),
            "{refresh:?}"
        );
        driver.search("");
        driver.click("Back", "Add");
        settle();
        assert!(driver.press(Key::J, M::CONTROL_MASK | M::SHIFT_MASK));
        driver.snapshot("2-conflict");
        let back = driver.row_texts("Back");
        assert!(
            back.iter().any(|text| text.ends_with("is used by Refresh")),
            "{back:?}"
        );
        driver.click("Back", "Replace");
        settle();
        let saved = file();
        assert!(
            saved.contains("\"<Control><Shift>j\" = \"nav.back\""),
            "{saved}"
        );
        assert_eq!(
            saved
                .lines()
                .filter(|line| line.to_lowercase().contains("shift>j\""))
                .count(),
            1,
            "one entry per key, in the hand-written spelling:\n{saved}"
        );
        assert!(
            !driver
                .row_texts("Refresh")
                .iter()
                .any(|text| text.contains("j"))
        );

        // 5. A bare letter is refused and capture keeps waiting; F6 is allowed.
        //    A key another row uses asks first, and Cancel saves nothing.
        driver.click("Zoom in", "Add");
        settle();
        assert!(driver.press(Key::a, M::empty()));
        driver.snapshot("3-refused");
        let zoom = driver.row_texts("Zoom in");
        assert!(
            zoom.iter()
                .any(|text| text.starts_with("Add Ctrl, Alt or Super")),
            "{zoom:?}"
        );
        assert!(driver.press(Key::F6, M::empty()));
        settle();
        assert!(
            file().contains("F6 = \"view.zoom-in\"")
                || file().contains("\"F6\" = \"view.zoom-in\""),
            "{}",
            file()
        );
        assert!(has(&two, Key::F6, M::empty()));
        let before_cancel = file();
        driver.click("Zoom in", "Add");
        settle();
        assert!(driver.press(Key::t, M::CONTROL_MASK));
        let zoom = driver.row_texts("Zoom in");
        assert!(
            zoom.iter().any(|text| text.ends_with("is used by New tab")),
            "{zoom:?}"
        );
        driver.click("Zoom in", "Cancel");
        settle();
        assert_eq!(file(), before_cancel, "Cancel writes nothing");
        driver.click("Zoom in", "Add");
        settle();
        assert!(
            driver.press(Key::Escape, M::empty()),
            "Escape ends capture inside the dialog"
        );
        settle();
        assert_eq!(file(), before_cancel, "Escape writes nothing");

        // 6. Reset Back, then Reset All.
        driver.click("Back", "Reset");
        settle();
        let saved = file();
        assert!(!saved.contains("nav.back"), "{saved}");
        assert!(!saved.contains("\"<Alt>Left\" = \"\""), "{saved}");
        for ui in [&one, &two] {
            assert!(
                has(ui, Key::Left, M::ALT_MASK),
                "Alt+Left is back in every window"
            );
            assert!(!has(ui, Key::b, M::CONTROL_MASK | M::SHIFT_MASK));
        }
        driver.reset_all_confirmed();
        settle();
        let saved = file();
        assert!(!saved.contains("F6"), "{saved}");
        // 7. The hand-written comment and the editor-unlisted entry survive.
        assert!(
            saved.contains("# keep this comment: written by hand"),
            "{saved}"
        );
        assert!(
            saved.contains("\"<Control>1\" = { command = \"tab.focus\", index = 0 }"),
            "{saved}"
        );
        assert!(
            has(&one, Key::_1, M::CONTROL_MASK),
            "the hand-written Ctrl+1 still runs"
        );

        driver.dialog.close();
        settle();
        assert!(
            !process.hotkeys_blocked(first),
            "closing the dialog unblocks the hotkeys"
        );
        drop(driver);
        for ui in [&one, &two] {
            ui.window().destroy();
        }
        settle();
        drop(process);

        // 8. A config that does not parse: the dialog says so and nothing moves.
        let broken_scratch = search_scratch("shortcut-editor-broken");
        let broken = broken_scratch.root.join("config.toml");
        let broken_text = format!("{hand_written}\nbroken = \"oops\n");
        std::fs::write(&broken, &broken_text).expect("broken scratch config");
        let runtime = Rc::new(crate::search::SearchRuntime::with_service(Arc::new(
            crate::search::SearchService::new(),
        )));
        let process = gtk_search_process(&broken_scratch, &application, runtime);
        let window = seed_gtk_window(&process, broken_scratch.root.join("home"));
        let ui = process.window(window).expect("broken-config window");
        ui.window().present();
        settle();
        let before = ui.hotkey_triggers_for_tests();
        let driver = crate::hotkeys::testing::open(&ui);
        settle();
        driver.click("Back", "Add");
        settle();
        assert!(driver.press(Key::B, M::CONTROL_MASK | M::SHIFT_MASK));
        settle();
        driver.snapshot("4-cant-save");
        let back = driver.row_texts("Back");
        assert!(
            back.iter()
                .any(|text| text == "Can't save: config.toml has an error"),
            "{back:?}"
        );
        driver.remove_chip("Back", "<Alt>Left");
        settle();
        assert_eq!(
            std::fs::read_to_string(&broken).expect("read broken config"),
            broken_text,
            "a file that did not parse is never written"
        );
        assert_eq!(ui.hotkey_triggers_for_tests(), before, "no shortcut moved");
        let _ = driver.global_text();
        driver.dialog.close();
        settle();
    }
}
