# P2bu: no crash record when the desktop session just ended

Built by Claude on 2026-12-12 from `561ace7` (P2bt notes, 0.3.3), from the brief
`gimbal-files-prompts/phase2/P2bu-no-false-crash-on-logout.md`. Kyle said "go ahead and build it".

## Why

**[observed]** Kyle's `crashes/2026-12-12T16-47-07.464.log` (and `2026-12-12T14-05-37.365.log`,
`2026-12-11T07-31-35.468.log`) each end at a logout in the journal (`Mango IPC workspace socket lost
(hangup)`, `Wayland display closed … Broken pipe`, logind `Session N logged out`). There was no panic,
no fatal-signal line, no `quit:` line, and no coredump. The running marker survived, so the next start
saved a crash record and showed the crash notice.

## Step 1: how the process ends

- **[read]** GDK's Wayland backend logs one `g_message` and then calls `_exit(1)` when the display
  connection goes away: gtk-4.22.4 `gdk/wayland/gdkeventsource.c:164` ("Error flushing display"),
  `:182` ("Lost connection to Wayland compositor."), `:189` ("Error reading events from display"),
  `:316`, `:327` and `gdkdisplay-wayland.c:1238` ("Error %d (%s) dispatching to Wayland display.").
  `_exit` runs no `atexit` hook, no GApplication shutdown and no signal handler, so the brief's
  `atexit` idea could not work.
- **[observed]** The same four strings are in the running GTK, 4.24.1
  (`/nix/store/xvw5x4mnyx8mdbwcsclvfyq7ka04s2nz-gtk4-4.24.1/lib/libgtk-4.so.1`, `grep -c -a`: 1 each).
- **[observed]** Repro with the installed 0.3.3 (`/nix/store/a3k2lbkq…-gimbal-files-0.3.3`) on a
  private headless Mango (`~/mango/build-local/mango`, `MANGO_NO_SESSION=1`, `WLR_BACKENDS=headless`),
  a private `dbus-daemon`, scratch `XDG_*` under `/tmp/gimbal-p2bu/repro-old`. SIGTERM to that private
  Mango after 4 s:

  ```
  marker before: logs running session.toml
  app exit status 1
  marker after: logs running session.toml
  --- app stderr
  Gdk-Message: 17:23:46.358: Lost connection to Wayland compositor.
  ```

  The log's last line was the 1.3 s session save. That matches Kyle's runs: GDK's message is level
  `Message`, which our GLib writer only copied to the file with `GIMBAL_LOG=1`, so it never reached
  `gimbal.log`.
- So it is not SIGKILL. The brief's step 3 route (session id / boot id in the marker) isn't needed.

## What changed

- `crates/fm-core/src/logfile.rs`:
  - `is_display_lost_message(domain, message)`: domain `Gdk` and one of GDK's four "display
    lost" texts (above). Nothing else matches: other domains, other `Error …` messages and
    GDK's frame-timing warning don't.
  - `remove_marker_if_own(path, pid)`: removes the `running` marker only if it holds `pid`.
    A missing, unreadable or other run's marker stays.
  - Tests: `gdks_display_lost_messages_are_recognised`, `only_the_runs_own_marker_is_removed`.
- `crates/fm-ui/src/log.rs`:
  - `OWN_MARKER`: set by `init_primary` only when it wrote the marker. `init_portal` (the picker)
    never sets it, so the picker can never remove the primary's marker.
  - The GLib writer checks every record (any level) with `is_display_lost_message` first. On a match,
    `display_lost` always writes `quit: display lost (<GDK's text>); the session ended, so this isn't
    a crash` to the log, then calls `remove_marker_if_own(OWN_MARKER, our pid)`. Then the default
    writer prints GDK's message as before, and GDK calls `_exit(1)`.
  - No new `unsafe`. The writer may run on any thread: `display_lost` takes only the log sink's
    mutex (the same one every log line takes) and does one file read and one remove.
- Real crashes are unchanged: a panic, SIGSEGV/SIGABRT/SIGBUS, an out-of-memory kill or a kill -9
  never goes through GDK's message, so the marker stays and the next start saves a record.
- Not done: no session save on display loss. The session is saved about a second after every change
  (the log shows `session: saved` 1.3 s after start), and calling into the app from inside GDK's
  dispatch would risk re-entering `RefCell`s. **[inferred]** At most the last second of tab
  changes before a logout can be lost, as before.

## Verified

- **[observed]** `scripts/check.sh` in `shells/rust-gtk.nix`: fmt, clippy `-D warnings`,
  `cargo test --workspace` on a private Broadway (`headless.sh: private Broadway (pid 644556, :40)`),
  1,486 passed, 0 failed (the two new tests included), release build, `cargo deny check`
  (advisories, bans, licenses, sources ok). `all checks passed`. No `gtk4-broadwayd` left after.
- **[observed]** Live, `target/release/gimbal-files`, the same private headless Mango + private bus +
  scratch `XDG_*` as the repro (`/tmp/gimbal-p2bu/live-a`, `live-b`), each run about 4 s:
  - A1, private Mango exits: exit status 1, stderr `Gdk-Message: … Lost connection to Wayland
    compositor.`, marker after: `logs session.toml` (gone). Log:
    `quit: display lost (Lost connection to Wayland compositor.); the session ended, so this isn't a crash`.
  - A2, start again on the same state: no `crash:` line, `crashes/` not created, then SIGTERM:
    `quit: signal received; quitting cleanly`, exit 0, marker gone (unchanged behaviour).
  - B1, `kill -SEGV` while the compositor lives: exit 139, log `fatal signal 11`, marker stays.
  - B2, start again: `crash: saved 2026-12-12T17-26-05.180.log for the unclean run …` and the record
    is in `crashes/`. Real crashes are still reported.
  - After each run, the private Mango and bus PIDs were gone; no bus-activated services were left.
    B1's SIGSEGV leaves a core of the test build in `coredumpctl` (expected).
- Not checked live: the crash notice's text in the first window. **[read]** It is driven by the same
  `CRASH_NOTICE` that A2 never set and B2 did, so it follows the `crash:` line.

## Needs Kyle (after release)

- With Gimbal Files open, log out and back in. The next start shows no crash notice, `crashes/`
  gets no new file, and `gimbal.log` has a `quit: display lost (…)` line at the logout. His three
  existing records stay.

## Outside this repo

- The README row for P2bu in `gimbal-files-prompts/phase2/README.md` (updated).
- Separate question, not Gimbal Files: why the 17:07:24 session ended (Kyle's logout, Gimbal
  Manager asking for one after the NixOS switch, or a compositor exit).

## Released

**[observed]** Released as **Gimbal Files 0.3.4** on Dec 12, 2026 (Kyle: "Release P2bu"): tag `v0.3.4`
at `19d3ff3` ("Release 0.3.4"; `scripts/check.sh` passed on it, 1486 tests), pushed with `561ace7`
and `ad204f3`. gimbal-nix main = stable = `a3914fc` (input `gimbal-files/v0.3.4`, CHANGELOG section
"Gimbal Files 0.3.4"). Kyle's system built from it without switching (`gimbal-files-0.3.4` in
`sw/bin`). Package cache gimbal-cache `5aec73e` (14 paths). Kyle's check after `gimbal update` is
under "Needs Kyle" above.
