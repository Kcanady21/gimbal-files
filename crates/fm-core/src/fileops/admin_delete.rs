// SPDX-License-Identifier: GPL-3.0-or-later
//! Delete as Administrator in one step (P2bt).
//!
//! P2bs deleted through `admin://`: one GVfs request per entry, each checked
//! by polkit, whose `auth_admin_keep` lasts five minutes. Kyle's 100,000-entry
//! backup sat at "0 of 0" for over ten minutes and asked for his password
//! every five. Now Files runs `pkexec gimbal-files-cli admin-delete -- PATH`
//! once: one password prompt per job, and the helper deletes the folder
//! directly with [`super::tree::delete_tree`] on half the cores.
//!
//! The helper writes one line per report on stdout ([`HelperLine`]) and stops
//! between entries when its stdin closes or says `cancel`, so Cancel in Files
//! (or Files going away) stops it. It refuses what the window refuses
//! ([`super::access::admin_refusal`]), judged against the home folder of the
//! user who ran pkexec, and never enters another drive.

use std::io::{BufRead, BufReader, Read, Write};

use gio::prelude::*;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use super::Reporter;
use super::access;
use super::tree::{self, DeleteProgress};

/// The helper's subcommand of `gimbal-files-cli`.
pub const SUBCOMMAND: &str = "admin-delete";

/// pkexec's exit codes when the password prompt was dismissed or failed.
const PKEXEC_NOT_AUTHORIZED: i32 = 126;
const PKEXEC_AUTH_FAILED: i32 = 127;

/// One line from the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperLine {
    Counting(u64),
    Deleting {
        deleted: u64,
        total: u64,
    },
    /// A sentence naming the path.
    Failure(String),
    /// Nothing was deleted: the path may not be changed as administrator.
    Refused(String),
    Finished {
        deleted: u64,
        failed: u64,
        cancelled: bool,
    },
}

impl HelperLine {
    pub fn to_line(&self) -> String {
        let one_line = |text: &str| text.replace(['\n', '\r'], " ");
        match self {
            HelperLine::Counting(found) => format!("counting {found}"),
            HelperLine::Deleting { deleted, total } => format!("deleting {deleted} {total}"),
            HelperLine::Failure(text) => format!("failure {}", one_line(text)),
            HelperLine::Refused(text) => format!("refused {}", one_line(text)),
            HelperLine::Finished {
                deleted,
                failed,
                cancelled,
            } => format!("finished {deleted} {failed} {}", u8::from(*cancelled)),
        }
    }

    pub fn parse(line: &str) -> Option<HelperLine> {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        let numbers = || -> Option<Vec<u64>> { rest.split(' ').map(|n| n.parse().ok()).collect() };
        match word {
            "counting" => Some(HelperLine::Counting(rest.parse().ok()?)),
            "deleting" => match numbers()?.as_slice() {
                [deleted, total] => Some(HelperLine::Deleting {
                    deleted: *deleted,
                    total: *total,
                }),
                _ => None,
            },
            "failure" => Some(HelperLine::Failure(rest.to_string())),
            "refused" => Some(HelperLine::Refused(rest.to_string())),
            "finished" => match numbers()?.as_slice() {
                [deleted, failed, cancelled] => Some(HelperLine::Finished {
                    deleted: *deleted,
                    failed: *failed,
                    cancelled: *cancelled != 0,
                }),
                _ => None,
            },
            _ => None,
        }
    }
}

/// The home folder of `uid` in `passwd` text (its sixth field).
pub fn passwd_home(passwd: &str, uid: u32) -> Option<PathBuf> {
    passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.len() >= 6 && fields[2].parse::<u32>().ok()? == uid)
            .then(|| PathBuf::from(fields[5]))
    })
}

/// The home folder the guard rails protect: that of the user who ran pkexec
/// (`PKEXEC_UID`), else this process's own.
fn protected_home() -> PathBuf {
    let from_pkexec = std::env::var("PKEXEC_UID")
        .ok()
        .and_then(|uid| uid.parse::<u32>().ok())
        .and_then(|uid| passwd_home(&std::fs::read_to_string("/etc/passwd").ok()?, uid));
    let home = from_pkexec.unwrap_or_else(glib::home_dir);
    std::fs::canonicalize(&home).unwrap_or(home)
}

/// Why the helper won't delete `path`, or `None`. The path must be absolute;
/// the guard rails are checked on it with links resolved, as the window does.
pub fn refusal(path: &Path, home: &Path, mount_roots: &[PathBuf]) -> Option<String> {
    if !path.is_absolute() {
        return Some(format!("{} isn't a full path.", path.display()));
    }
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    access::admin_refusal(&resolved, home, mount_roots)
}

/// The helper itself, run as root by pkexec: delete each of `paths`, write
/// [`HelperLine`]s to `out`, stop when `input` closes or says `cancel`.
/// Returns the exit code: 0 all gone, 1 something stayed, 2 refused.
pub fn helper_main(
    paths: &[PathBuf],
    input: impl Read + Send + 'static,
    out: &mut dyn Write,
) -> u8 {
    let home = protected_home();
    let roots = access::mount_roots();
    let mut say = |line: HelperLine| {
        let _ = writeln!(out, "{}", line.to_line());
        let _ = out.flush();
    };
    if paths.is_empty() {
        say(HelperLine::Refused("No folder was given.".to_string()));
        return 2;
    }
    for path in paths {
        if let Some(refused) = refusal(path, &home, &roots) {
            say(HelperLine::Refused(refused));
            return 2;
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut lines = BufReader::new(input).lines();
            while let Some(Ok(line)) = lines.next() {
                if line.trim() == "cancel" {
                    break;
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
    }
    let threads = tree::worker_threads();
    let (mut deleted, mut failed, mut cancelled) = (0, 0, false);
    for path in paths {
        let outcome = tree::delete_tree(
            path,
            threads,
            true,
            &|| stop.load(Ordering::Relaxed),
            &mut |progress| {
                say(match progress {
                    DeleteProgress::Counting(found) => HelperLine::Counting(found),
                    DeleteProgress::Deleting {
                        deleted: done,
                        total,
                    } => HelperLine::Deleting {
                        deleted: done,
                        total,
                    },
                })
            },
        );
        for failure in &outcome.failures {
            say(HelperLine::Failure(failure.clone()));
        }
        deleted += outcome.deleted;
        failed += outcome.failed;
        if outcome.cancelled {
            cancelled = true;
            break;
        }
    }
    say(HelperLine::Finished {
        deleted,
        failed,
        cancelled,
    });
    u8::from(failed > 0 || cancelled)
}

/// `gimbal-files-cli` beside this program (the same folder in a Nix package
/// and in a cargo build).
pub fn helper_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let helper = exe.parent()?.join("gimbal-files-cli");
    helper.is_file().then_some(helper)
}

/// The command Files runs: `pkexec HELPER admin-delete -- PATH`.
pub fn helper_command(helper: &Path, path: &Path) -> Command {
    let mut command = Command::new("pkexec");
    command
        .arg(helper)
        .arg(SUBCOMMAND)
        .arg("--")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Files' side: run the helper for `path` and feed its reports to the bar.
/// `Err("cancelled")` when Cancel stopped it.
pub(super) fn delete_as_admin(
    path: &Path,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
) -> Result<(), String> {
    let helper = helper_program().ok_or_else(|| {
        "the administrator helper (gimbal-files-cli) isn't installed beside Gimbal Files"
            .to_string()
    })?;
    let command = helper_command(&helper, path);
    run_helper(command, reporter, cancellable)
}

/// Run a helper command (pkexec in Files; the helper directly in tests) and
/// follow its lines.
pub(super) fn run_helper(
    mut command: Command,
    reporter: &mut Reporter<'_>,
    cancellable: &gio::Cancellable,
) -> Result<(), String> {
    super::log_event(&format!("admin delete: running {command:?}"));
    let mut child = command
        .spawn()
        .map_err(|error| format!("couldn't start the administrator helper: {error}"))?;
    let mut stdin = child.stdin.take();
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
    let base_done = reporter.bytes_done;
    let base_total = reporter.bytes_total.unwrap_or(0);
    let mut failures = Vec::new();
    let mut refused = None;
    let mut finished = None;
    loop {
        if cancellable.is_cancelled() && stdin.is_some() {
            if let Some(mut pipe) = stdin.take() {
                let _ = writeln!(pipe, "cancel");
            }
            super::log_event("admin delete: cancel sent");
        }
        let line = match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match HelperLine::parse(&line) {
            Some(HelperLine::Counting(found)) => {
                reporter.counted = Some(found);
                reporter.report();
            }
            Some(HelperLine::Deleting { deleted, total }) => {
                reporter.counted = None;
                reporter.bytes_total = Some(base_total + total);
                reporter.bytes_done = base_done + deleted;
                reporter.report();
            }
            Some(HelperLine::Failure(text)) => {
                super::log_event(&format!("admin delete: {text}"));
                failures.push(text);
            }
            Some(HelperLine::Refused(text)) => refused = Some(text),
            Some(HelperLine::Finished {
                deleted,
                failed,
                cancelled,
            }) => finished = Some((deleted, failed, cancelled)),
            None => super::log_event(&format!("admin delete: unreadable line {line:?}")),
        }
    }
    drop(stdin);
    let status = child
        .wait()
        .map_err(|error| format!("the administrator helper stopped: {error}"))?;
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    super::log_event(&format!(
        "admin delete: helper exited {status}; finished {finished:?}; {}",
        stderr.trim()
    ));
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
                .unwrap_or_else(|| "some items couldn't be deleted".to_string());
            Err(if failed > 1 {
                format!("{first} (and {} more)", failed - 1)
            } else {
                first
            })
        }
        None => match status.code() {
            Some(PKEXEC_NOT_AUTHORIZED | PKEXEC_AUTH_FAILED) => {
                Err("the administrator password wasn't given, so nothing was deleted".to_string())
            }
            _ => Err(format!(
                "the administrator helper stopped early ({status}){}",
                if stderr.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", stderr.trim())
                }
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_survive_a_round_trip() {
        for line in [
            HelperLine::Counting(12_345),
            HelperLine::Deleting {
                deleted: 5,
                total: 99,
            },
            HelperLine::Failure("couldn't delete /a b: Permission denied".to_string()),
            HelperLine::Refused("Gimbal won't change /etc as administrator.".to_string()),
            HelperLine::Finished {
                deleted: 98,
                failed: 1,
                cancelled: false,
            },
            HelperLine::Finished {
                deleted: 0,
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
        assert_eq!(HelperLine::parse("deleting 1"), None);
        assert_eq!(HelperLine::parse("hello"), None);
    }

    #[test]
    fn the_protected_home_comes_from_passwd() {
        let passwd = "root:x:0:0::/root:/bin/sh\nkyle:x:1000:100:Kyle:/home/kyle:/bin/bash\n";
        assert_eq!(passwd_home(passwd, 1000), Some(PathBuf::from("/home/kyle")));
        assert_eq!(passwd_home(passwd, 0), Some(PathBuf::from("/root")));
        assert_eq!(passwd_home(passwd, 7), None);
    }

    #[test]
    fn the_helper_refuses_what_the_window_refuses() {
        let home = Path::new("/home/kyle");
        let roots = vec![PathBuf::from("/"), PathBuf::from("/mnt/WD-Blue-SSD")];
        assert!(refusal(Path::new("relative/path"), home, &roots).is_some());
        assert!(refusal(Path::new("/etc/nixos"), home, &roots).is_some());
        assert!(refusal(Path::new("/home/kyle"), home, &roots).is_some());
        assert!(refusal(Path::new("/home"), home, &roots).is_some());
        assert!(refusal(Path::new("/mnt/WD-Blue-SSD"), home, &roots).is_some());
        assert_eq!(
            refusal(
                Path::new("/mnt/WD-Blue-SSD/01.) Cosmic OS Backup"),
                home,
                &roots
            ),
            None
        );
    }

    #[test]
    fn the_helper_deletes_reports_and_refuses_with_nothing_changed() {
        let scratch = std::env::temp_dir().join(format!(
            "gimbal-p2bt-helper-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let tree = scratch.join("tree");
        std::fs::create_dir_all(tree.join("a")).unwrap();
        for index in 0..50 {
            std::fs::write(tree.join(format!("a/{index}")), "x").unwrap();
        }
        // An input that never ends: the helper isn't told to stop.
        let (_keep, input) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut out = Vec::new();
        let code = helper_main(std::slice::from_ref(&tree), input, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!tree.exists());
        let last = text.lines().last().and_then(HelperLine::parse);
        assert_eq!(
            last,
            Some(HelperLine::Finished {
                deleted: 52,
                failed: 0,
                cancelled: false
            })
        );

        let mut out = Vec::new();
        let code = helper_main(&[PathBuf::from("/etc")], std::io::empty(), &mut out);
        assert_eq!(code, 2);
        assert!(String::from_utf8(out).unwrap().starts_with("refused "));
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_closed_input_stops_the_helper() {
        let scratch = std::env::temp_dir().join(format!(
            "gimbal-p2bt-helper-stop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let tree = scratch.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("a"), "x").unwrap();
        // `cancel` arrives before the walk starts (empty input closes at once
        // too); the folder may or may not be gone by then, but the helper
        // must report and exit rather than hang.
        let mut out = Vec::new();
        let code = helper_main(
            std::slice::from_ref(&tree),
            std::io::Cursor::new(b"cancel\n".to_vec()),
            &mut out,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.lines().last().unwrap().starts_with("finished "),
            "{text}"
        );
        assert!(code <= 1);
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
