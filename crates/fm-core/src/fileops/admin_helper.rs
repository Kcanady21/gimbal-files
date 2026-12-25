// SPDX-License-Identifier: GPL-3.0-or-later
//! The administrator helper: Delete as Administrator, Make Mine and Copy as
//! Administrator in one step each (P2bt).
//!
//! P2bs did these through `admin://`: one GVfs request per entry, each
//! checked by polkit, whose `auth_admin_keep` lasts five minutes. Kyle's
//! 100,000-entry backup sat at "0 of 0" for over ten minutes and asked for
//! his password every five. Now a job that needs the administrator starts
//! `pkexec gimbal-files-cli admin-session` once (one password prompt) and
//! sends it [`Order`]s on its stdin, one per line. The helper does each one
//! directly with [`super::tree`] and answers with [`HelperLine`]s on stdout,
//! ending each order with [`HelperLine::Finished`].
//!
//! The helper stops between entries when its stdin says `cancel` (Cancel in
//! Files), then exits; when its stdin closes it finishes what it was sent and
//! exits. It works for the user
//! who ran pkexec (`PKEXEC_UID`): deletes and Make Mine refuse what the window
//! refuses ([`super::access::admin_refusal`]) and never enter another drive;
//! copies go only into a new name inside one of that user's own folders, and
//! every copy belongs to that user.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use gio::prelude::*;

use super::Reporter;
use super::access;
use super::tree::{self, TreeOutcome, TreeProgress};

/// The helper's subcommand of `gimbal-files-cli`.
pub const SUBCOMMAND: &str = "admin-session";

/// pkexec's exit codes when the password prompt was dismissed or failed.
const PKEXEC_NOT_AUTHORIZED: i32 = 126;
const PKEXEC_AUTH_FAILED: i32 = 127;

/// One job for the helper, from Files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    Delete(PathBuf),
    /// Make Mine: give the tree to the user, owner read and write added.
    Own(PathBuf),
    /// Copy as Administrator: source, then the new target.
    Copy(PathBuf, PathBuf),
}

fn hex(path: &Path) -> String {
    path.as_os_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unhex(text: &str) -> Option<PathBuf> {
    if !text.len().is_multiple_of(2) || text.is_empty() {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect();
    Some(PathBuf::from(OsString::from_vec(bytes?)))
}

impl Order {
    /// Paths travel as hex, so any file name (spaces, new lines, bytes that
    /// aren't UTF-8) fits on one line.
    pub fn to_line(&self) -> String {
        match self {
            Order::Delete(path) => format!("delete {}", hex(path)),
            Order::Own(path) => format!("own {}", hex(path)),
            Order::Copy(from, to) => format!("copy {} {}", hex(from), hex(to)),
        }
    }

    pub fn parse(line: &str) -> Option<Order> {
        let mut words = line.split(' ');
        let order = match (words.next()?, words.next(), words.next()) {
            ("delete", Some(path), None) => Order::Delete(unhex(path)?),
            ("own", Some(path), None) => Order::Own(unhex(path)?),
            ("copy", Some(from), Some(to)) => Order::Copy(unhex(from)?, unhex(to)?),
            _ => return None,
        };
        words.next().is_none().then_some(order)
    }
}

/// One line from the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperLine {
    Counting(u64),
    /// Entries (delete, Make Mine) or bytes (copy) done of the total.
    Progress {
        done: u64,
        total: u64,
    },
    /// A sentence naming the path.
    Failure(String),
    /// Nothing was changed: the order isn't allowed.
    Refused(String),
    /// The end of one order.
    Finished {
        done: u64,
        failed: u64,
        cancelled: bool,
    },
}

impl HelperLine {
    pub fn to_line(&self) -> String {
        let one_line = |text: &str| text.replace(['\n', '\r'], " ");
        match self {
            HelperLine::Counting(found) => format!("counting {found}"),
            HelperLine::Progress { done, total } => format!("progress {done} {total}"),
            HelperLine::Failure(text) => format!("failure {}", one_line(text)),
            HelperLine::Refused(text) => format!("refused {}", one_line(text)),
            HelperLine::Finished {
                done,
                failed,
                cancelled,
            } => format!("finished {done} {failed} {}", u8::from(*cancelled)),
        }
    }

    pub fn parse(line: &str) -> Option<HelperLine> {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        let numbers = || -> Option<Vec<u64>> { rest.split(' ').map(|n| n.parse().ok()).collect() };
        match word {
            "counting" => Some(HelperLine::Counting(rest.parse().ok()?)),
            "progress" => match numbers()?.as_slice() {
                [done, total] => Some(HelperLine::Progress {
                    done: *done,
                    total: *total,
                }),
                _ => None,
            },
            "failure" => Some(HelperLine::Failure(rest.to_string())),
            "refused" => Some(HelperLine::Refused(rest.to_string())),
            "finished" => match numbers()?.as_slice() {
                [done, failed, cancelled] => Some(HelperLine::Finished {
                    done: *done,
                    failed: *failed,
                    cancelled: *cancelled != 0,
                }),
                _ => None,
            },
            _ => None,
        }
    }
}

/// The user the helper works for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperUser {
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

/// `(gid, home)` of `uid` in `passwd` text (fields four and six).
pub fn passwd_entry(passwd: &str, uid: u32) -> Option<(u32, PathBuf)> {
    passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 6 || fields[2].parse::<u32>().ok()? != uid {
            return None;
        }
        Some((fields[3].parse().ok()?, PathBuf::from(fields[5])))
    })
}

/// The user who ran pkexec (`PKEXEC_UID`), else this process's own user.
fn helper_user() -> Option<HelperUser> {
    let uid = match std::env::var("PKEXEC_UID") {
        Ok(uid) => uid.parse::<u32>().ok()?,
        Err(_) => crate::admin::current_uid().ok()?,
    };
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let (gid, home) = passwd_entry(&passwd, uid).unwrap_or((uid, glib::home_dir()));
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    Some(HelperUser { uid, gid, home })
}

/// The item the helper deletes or takes over when asked for `path`, or why it
/// won't. The path must be absolute. The guard rails are checked with links
/// resolved, as the window does, and the path that was checked is the one
/// that's returned: the jobs in [`tree`] follow no link after this.
pub fn item(path: &Path, home: &Path, mount_roots: &[PathBuf]) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("{} isn't a full path.", path.display()));
    }
    let item = tree::resolve_item(path)
        .map_err(|error| format!("{} can't be found: {error}", path.display()))?;
    // A link is judged by where it leads too, though only the link is changed.
    let leads_to = std::fs::canonicalize(&item).unwrap_or_else(|_| item.clone());
    match [&item, &leads_to]
        .iter()
        .find_map(|path| access::admin_refusal(path, home, mount_roots))
    {
        Some(refusal) => Err(refusal),
        None => Ok(item),
    }
}

/// Where the helper copies to when asked for `target`, or why it won't: a new
/// name directly inside a folder that belongs to `uid`, outside the system
/// folders. The folder may be reached through links; the one they lead to is
/// the one that's checked, and the one that's returned.
pub fn copy_target(target: &Path, uid: u32) -> Result<PathBuf, String> {
    let refuse = |why: &str| Err(format!("Gimbal won't copy to {}: {why}.", target.display()));
    if !target.is_absolute() {
        return refuse("it isn't a full path");
    }
    let (Some(folder), Some(name)) = (target.parent(), target.file_name()) else {
        return refuse("it has no folder");
    };
    let Ok(folder) = std::fs::canonicalize(folder) else {
        return refuse("that folder isn't there");
    };
    if access::SYSTEM_FOLDERS
        .iter()
        .any(|system| folder.starts_with(system))
    {
        return refuse("that's a system folder");
    }
    match std::fs::symlink_metadata(&folder) {
        Ok(meta) if meta.is_dir() && meta.uid() == uid => {}
        Ok(meta) if meta.is_dir() => return refuse("that folder isn't yours"),
        _ => return refuse("that folder isn't there"),
    }
    let resolved = folder.join(name);
    if std::fs::symlink_metadata(&resolved).is_ok() {
        return refuse("it already exists");
    }
    Ok(resolved)
}

/// The helper itself, run as root by pkexec: run [`Order`]s from `input` in
/// turn until it closes or says `cancel`, write [`HelperLine`]s to `out`. Returns
/// the exit code: 0 everything done, 1 something stayed or was stopped,
/// 2 an order was refused or couldn't be read.
pub fn session_main(input: impl Read + Send + 'static, out: &mut dyn Write) -> u8 {
    let mut say = |line: HelperLine| {
        let _ = writeln!(out, "{}", line.to_line());
        let _ = out.flush();
    };
    let Some(user) = helper_user() else {
        say(HelperLine::Refused(
            "The user who asked isn't known.".to_string(),
        ));
        return 2;
    };
    // `cancel` stops the running order between entries and ends the
    // session. A closed input (Files finished the job, or went away) lets
    // the orders already sent finish, then ends it.
    let stop = Arc::new(AtomicBool::new(false));
    let (send, orders) = mpsc::channel::<String>();
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(input).lines() {
                let Ok(line) = line else { break };
                if line.trim() == "cancel" {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                if send.send(line).is_err() {
                    break;
                }
            }
        });
    }
    let roots = access::mount_roots();
    let threads = tree::worker_threads();
    let mut code = 0;
    while let Ok(line) = orders.recv() {
        let order = match Order::parse(&line) {
            None => Err("Gimbal sent an order the helper doesn't know.".to_string()),
            Some(Order::Delete(path)) => item(&path, &user.home, &roots).map(Order::Delete),
            Some(Order::Own(path)) => item(&path, &user.home, &roots).map(Order::Own),
            Some(Order::Copy(from, to)) => copy_target(&to, user.uid).and_then(|to| {
                tree::resolve_item(&from)
                    .map(|from| Order::Copy(from, to))
                    .map_err(|error| format!("{} can't be found: {error}", from.display()))
            }),
        };
        let order = match order {
            Ok(order) => order,
            Err(why) => {
                say(HelperLine::Refused(why));
                say(HelperLine::Finished {
                    done: 0,
                    failed: 0,
                    cancelled: false,
                });
                code = 2;
                continue;
            }
        };
        let stopped = || stop.load(Ordering::Relaxed);
        let mut report = |progress: TreeProgress| {
            say(match progress {
                TreeProgress::Counting(found) => HelperLine::Counting(found),
                TreeProgress::Working { done, total } => HelperLine::Progress { done, total },
            })
        };
        let outcome: TreeOutcome = match order {
            Order::Delete(path) => tree::delete_tree(&path, threads, true, &stopped, &mut report),
            Order::Own(path) => tree::own_tree(
                &path,
                user.uid,
                user.gid,
                threads,
                true,
                &stopped,
                &mut report,
            ),
            Order::Copy(from, to) => {
                tree::copy_tree_owned(&from, &to, user.uid, user.gid, &stopped, &mut report)
            }
        };
        for failure in &outcome.failures {
            say(HelperLine::Failure(failure.clone()));
        }
        say(HelperLine::Finished {
            done: outcome.done,
            failed: outcome.failed,
            cancelled: outcome.cancelled,
        });
        if outcome.failed > 0 || outcome.cancelled {
            code = code.max(1);
        }
        if outcome.cancelled {
            break;
        }
    }
    code
}

/// `gimbal-files-cli` beside this program (the same folder in a Nix package
/// and in a cargo build).
pub fn helper_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let helper = exe.parent()?.join("gimbal-files-cli");
    helper.is_file().then_some(helper)
}

/// Files' side of one helper: started at a job's first administrator step,
/// reused by the rest of that job, ended when the job ends (closing its stdin
/// ends the helper).
pub(super) struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    /// Set once the helper is gone: every later order fails with this,
    /// without a second password prompt.
    gone: Option<String>,
}

impl Session {
    /// `pkexec HELPER admin-session`: the one password prompt.
    pub(super) fn start() -> Result<Session, String> {
        let helper = helper_program().ok_or_else(|| {
            "the administrator helper (gimbal-files-cli) isn't installed beside Gimbal Files"
                .to_string()
        })?;
        let mut command = Command::new("pkexec");
        command.arg(helper).arg(SUBCOMMAND);
        Session::start_with(command)
    }

    /// Start `command` as the helper (pkexec in Files; a script in tests).
    pub(super) fn start_with(mut command: Command) -> Result<Session, String> {
        super::log_event(&format!("admin helper: starting {command:?}"));
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("couldn't start the administrator helper: {error}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("the helper has no output")?;
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Session {
            child,
            stdin,
            lines,
            gone: None,
        })
    }

    /// Send `order`, feed the helper's reports to the bar, and answer when
    /// it finishes. `Err("cancelled")` when Cancel stopped it.
    pub(super) fn run(
        &mut self,
        order: &Order,
        reporter: &mut Reporter<'_>,
        cancellable: &gio::Cancellable,
    ) -> Result<(), String> {
        if let Some(gone) = &self.gone {
            return Err(gone.clone());
        }
        super::log_event(&format!("admin helper: {order:?}"));
        let sent = self
            .stdin
            .as_mut()
            .map(|pipe| writeln!(pipe, "{}", order.to_line()).and_then(|()| pipe.flush()));
        if !matches!(sent, Some(Ok(()))) {
            return Err(self.ended());
        }
        let base_done = reporter.bytes_done;
        let base_total = reporter.bytes_total.unwrap_or(0);
        let mut failures = Vec::new();
        let mut refused = None;
        let mut cancel_sent = false;
        let finished = loop {
            if cancellable.is_cancelled() && !cancel_sent {
                cancel_sent = true;
                if let Some(pipe) = self.stdin.as_mut() {
                    let _ = writeln!(pipe, "cancel").and_then(|()| pipe.flush());
                }
                super::log_event("admin helper: cancel sent");
            }
            let line = match self.lines.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => line,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
            };
            match HelperLine::parse(&line) {
                Some(HelperLine::Counting(found)) => {
                    reporter.counted = Some(found);
                    reporter.report();
                }
                Some(HelperLine::Progress { done, total }) => {
                    reporter.counted = None;
                    reporter.bytes_total = Some(base_total + total);
                    reporter.bytes_done = base_done + done;
                    reporter.report();
                }
                Some(HelperLine::Failure(text)) => {
                    super::log_event(&format!("admin helper: {text}"));
                    failures.push(text);
                }
                Some(HelperLine::Refused(text)) => refused = Some(text),
                Some(HelperLine::Finished {
                    done,
                    failed,
                    cancelled,
                }) => break Some((done, failed, cancelled)),
                None => super::log_event(&format!("admin helper: unreadable line {line:?}")),
            }
        };
        reporter.counted = None;
        if let Some(refused) = refused {
            return Err(refused);
        }
        match finished {
            Some((_, _, true)) => Err("cancelled".to_string()),
            Some((_, 0, false)) => Ok(()),
            Some((_, failed, false)) => {
                let first = failures
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "some items couldn't be changed".to_string());
                Err(if failed > 1 {
                    format!("{first} (and {} more)", failed - 1)
                } else {
                    first
                })
            }
            None => Err(self.ended()),
        }
    }

    /// The helper stopped answering: why, from its exit status, kept for
    /// every later order.
    fn ended(&mut self) -> String {
        if let Some(gone) = &self.gone {
            return gone.clone();
        }
        self.stdin = None;
        let status = self.child.wait();
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        super::log_event(&format!(
            "admin helper: ended {status:?}: {}",
            stderr.trim()
        ));
        let why = match status.as_ref().ok().and_then(|status| status.code()) {
            Some(PKEXEC_NOT_AUTHORIZED | PKEXEC_AUTH_FAILED) => {
                "the administrator password wasn't given, so nothing was changed".to_string()
            }
            _ => match stderr.trim() {
                "" => "the administrator helper stopped early".to_string(),
                text => format!("the administrator helper stopped early: {text}"),
            },
        };
        self.gone = Some(why.clone());
        why
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // A closed stdin ends the helper once its orders are done; a job
        // drops its session only after its last order finished.
        self.stdin = None;
        let _ = self.child.wait();
    }
}

/// Run `order` on the job's helper, starting it (the password prompt) the
/// first time the job needs it.
pub(super) fn run_order(
    session: &mut Option<Session>,
    order: &Order,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
) -> Result<(), String> {
    if session.is_none() {
        *session = Some(Session::start()?);
    }
    match session.as_mut() {
        Some(session) => session.run(order, reporter, cancellable),
        None => Err("the administrator helper isn't running".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gimbal-p2bt-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn orders_and_lines_survive_a_round_trip() {
        let odd = PathBuf::from(OsString::from_vec(b"/mnt/a b\n\xff (2)".to_vec()));
        for order in [
            Order::Delete(odd.clone()),
            Order::Own(PathBuf::from("/mnt/WD-Blue-SSD/01.) Cosmic OS Backup")),
            Order::Copy(odd.clone(), PathBuf::from("/home/kyle/Backup")),
        ] {
            assert!(!order.to_line().contains('\n'));
            assert_eq!(Order::parse(&order.to_line()), Some(order));
        }
        assert_eq!(Order::parse("delete"), None);
        assert_eq!(Order::parse("delete 2f61 2f62"), None);
        assert_eq!(Order::parse("copy 2f61"), None);
        assert_eq!(Order::parse("delete 2g"), None);
        for line in [
            HelperLine::Counting(12_345),
            HelperLine::Progress { done: 5, total: 99 },
            HelperLine::Failure("couldn't delete /a b: Permission denied".to_string()),
            HelperLine::Refused("Gimbal won't change /etc as administrator.".to_string()),
            HelperLine::Finished {
                done: 98,
                failed: 1,
                cancelled: false,
            },
            HelperLine::Finished {
                done: 0,
                failed: 0,
                cancelled: true,
            },
        ] {
            assert_eq!(HelperLine::parse(&line.to_line()), Some(line));
        }
        assert_eq!(
            HelperLine::Failure("two\nlines".to_string()).to_line(),
            "failure two lines"
        );
        assert_eq!(HelperLine::parse("progress 1"), None);
    }

    #[test]
    fn the_user_comes_from_passwd() {
        let passwd = "root:x:0:0::/root:/bin/sh\nkyle:x:1000:100:Kyle:/home/kyle:/bin/bash\n";
        assert_eq!(
            passwd_entry(passwd, 1000),
            Some((100, PathBuf::from("/home/kyle")))
        );
        assert_eq!(passwd_entry(passwd, 7), None);
    }

    #[test]
    fn the_helper_refuses_what_the_window_refuses() {
        let home = Path::new("/home/kyle");
        let roots = vec![PathBuf::from("/"), PathBuf::from("/mnt/WD-Blue-SSD")];
        for refused in [
            "relative/path",
            "/etc/nixos",
            "/home/kyle",
            "/home",
            "/mnt/WD-Blue-SSD",
        ] {
            assert!(item(Path::new(refused), home, &roots).is_err(), "{refused}");
        }

        // What was checked is what's returned, with the links on the way
        // resolved; a link itself stays the item, judged by where it leads.
        let dir = scratch("item");
        let real = std::fs::canonicalize(&dir).unwrap();
        std::fs::create_dir(dir.join("folder")).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("here")).unwrap();
        std::os::unix::fs::symlink("/etc", dir.join("etc")).unwrap();
        for path in ["folder", "here/folder", "here"] {
            let wanted = real.join(path.trim_start_matches("here/"));
            assert_eq!(item(&dir.join(path), home, &roots), Ok(wanted));
        }
        for path in ["etc", "etc/hostname", "here/etc/hostname"] {
            assert!(item(&dir.join(path), home, &roots).is_err(), "{path}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copies_go_only_to_a_new_name_in_the_users_own_folder() {
        let dir = scratch("copy-refusal");
        let uid = std::fs::metadata(&dir).unwrap().uid();
        let refused = |target: &Path, uid| copy_target(target, uid).unwrap_err();
        let new = std::fs::canonicalize(&dir).unwrap().join("new");
        assert_eq!(copy_target(&dir.join("new"), uid), Ok(new.clone()));
        std::fs::write(dir.join("taken"), "x").unwrap();
        assert!(refused(&dir.join("taken"), uid).contains("already exists"));
        assert!(refused(&dir.join("new"), uid + 1).contains("isn't yours"));
        assert!(refused(&dir.join("gone/new"), uid).contains("isn't there"));
        assert!(refused(Path::new("/etc/new"), 0).contains("system folder"));
        assert!(refused(Path::new("new"), uid).contains("full path"));

        // Through a link: the folder it leads to is what counts.
        std::os::unix::fs::symlink(&dir, dir.join("link")).unwrap();
        assert_eq!(copy_target(&dir.join("link/new"), uid), Ok(new));
        std::os::unix::fs::symlink("/etc", dir.join("etc")).unwrap();
        assert!(refused(&dir.join("etc/new"), uid).contains("system folder"));
        std::os::unix::fs::symlink("/", dir.join("root")).unwrap();
        assert!(refused(&dir.join("root/new"), uid).contains("isn't yours"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_runs_orders_in_turn_and_refuses_with_nothing_changed() {
        let dir = scratch("session");
        let tree = dir.join("tree");
        std::fs::create_dir_all(tree.join("a")).unwrap();
        for index in 0..50 {
            std::fs::write(tree.join(format!("a/{index}")), "x").unwrap();
        }
        let input = format!(
            "{}\n{}\n{}\n{}\n",
            Order::Own(tree.clone()).to_line(),
            Order::Copy(tree.clone(), dir.join("copy")).to_line(),
            Order::Delete(PathBuf::from("/etc")).to_line(),
            Order::Delete(tree.clone()).to_line(),
        );
        let mut out = Vec::new();
        let code = session_main(std::io::Cursor::new(input.into_bytes()), &mut out);
        let text = String::from_utf8(out).unwrap();
        let finished: Vec<HelperLine> = text
            .lines()
            .filter_map(HelperLine::parse)
            .filter(|line| matches!(line, HelperLine::Finished { .. }))
            .collect();
        assert_eq!(finished.len(), 4, "{text}");
        assert_eq!(
            finished[0],
            HelperLine::Finished {
                done: 52,
                failed: 0,
                cancelled: false
            }
        );
        assert_eq!(
            finished[1],
            HelperLine::Finished {
                done: 50,
                failed: 0,
                cancelled: false
            },
            "50 one-byte files copied"
        );
        assert!(text.contains("refused Gimbal won't change /etc as administrator."));
        assert_eq!(code, 2, "the refused order sets the code");
        assert!(!tree.exists(), "the last order ran after the refusal");
        assert_eq!(std::fs::read_dir(dir.join("copy/a")).unwrap().count(), 50);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancel_ends_the_session_before_anything_runs() {
        let dir = scratch("session-cancel");
        let input = format!("cancel\n{}\n", Order::Delete(dir.clone()).to_line());
        let mut out = Vec::new();
        let code = session_main(std::io::Cursor::new(input.into_bytes()), &mut out);
        assert_eq!(code, 0);
        assert!(out.is_empty(), "nothing ran");
        assert!(dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
