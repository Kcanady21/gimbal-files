# P2az: Ctrl+scroll changes the scale

Kyle asked on Nov 29 for Ctrl+scroll to increase and decrease the interface scale, like the
default Ctrl+= and Ctrl+-. A small, self-contained brief: one window controller and one pure
accumulator, no new dependency, no `unsafe`. Citations are `crate-version:path:line` from the
pinned sources, or GTK's C source under `../gimbal-refs/` unless noted.

Gates: `scripts/check.sh` with the 1.95.0 toolchain printed **all checks passed** (fmt,
clippy `-D warnings`, tests, release build, `cargo deny check`). Tests: **1209 passed, 0 failed,
31 ignored** across the workspace; `fm-ui` alone **579 passed, 13 ignored** (2026-11-29).
[observed]

Re-checked at 10:39–10:45 the same day: P2az's three files still pass `rustfmt --check`, and
the full `scripts/check.sh` ends with **all checks passed**. Tests: **1247 passed, 0 failed,
31 ignored** across the workspace (`fm-core` had grown from 561 to 599 with another brief's tests;
`fm-ui` alone 579 passed, 13 ignored). A first attempt stopped at fmt/clippy on
`crates/fm-core/src/archive/*` (mtimes 09:45–09:49, another brief's in-flight work); that work
was formatted concurrently and the global gates then passed, with no P2az file involved.
[observed]

Nothing was launched: Kyle's `gimbal-files` is running (`pgrep -a gimbal-files` → PID
2677947 at the first run, 2906748 at the re-check), so per CLAUDE.md the app was not started.
The live checks are listed at the end for Claude. [observed]

---

## What was built

**`crates/fm-ui/src/zoom_scroll.rs`** (new; `mod zoom_scroll;` in `main.rs`) — the pure part:

- `Zoom::{In, Out}` with `command()` returning `view.zoom-in` / `view.zoom-out`.
- `direction(dy)` — GTK's scroll deltas are negative upward, so up is `In`, down is `Out`, and
  zero is no step.
- `notches(dy, surface)` — a wheel already reports wheel notches; a touchpad's smooth gesture
  reports **surface units**. GTK's own constant is ten surface units to one notch
  (gtk-4.22.4:gtk/gtkeventcontrollerscroll.c:68, used at :407-415), so a surface delta is
  divided by ten. Without this a touchpad would step about ten times too fast.
- `at_limit(zoom, scale)` — compares against `fm_core::config::{MIN_SCALE, MAX_SCALE}`.
- `Accumulator` — `push(dy, now_ms) -> Option<Zoom>`, `finish()` for `scroll-end`, and
  `note_limit() -> bool` for the once-per-gesture log line.

**`crates/fm-ui/src/frame.rs`** — one `gtk::EventControllerScroll` on each main window, added in
`WindowUi::wire` beside the Escape key controller and before `install_hotkeys` (`frame.rs:872`):

- Flags are `VERTICAL`; the phase is `Capture`, so the window sees the scroll before the grid,
  sidebar or preview under the pointer (gtk4-0.11.5:src/auto/event_controller.rs:136 for the
  phase setter).
- `current_event_state()` is checked for `CONTROL_MASK`
  (gtk4-0.11.5:src/auto/event_controller.rs:49,
  gdk4-0.11.5:src/auto/flags.rs:528-529 for the mask). With no Ctrl the handler returns
  `Propagation::Proceed`, leaving ordinary scrolling untouched.
- The delta's unit comes from `controller.unit()` (gtk4-0.11.5:src/auto/event_controller_scroll.rs:55,
  v4_8+). GTK stores the current event's unit before emitting `scroll`
  (gtk-4.22.4:gtk/gtkeventcontrollerscroll.c:491), so it matches the delta in hand.
- A step dispatches through `WindowUi::dispatch(Caller::Ui, …)`, never by writing the config.
  The event is stopped in both outcomes so Ctrl+scroll never scrolls the view as well.

### Rate limit

**30 ms, one step per interval.** A wheel notch arrives as a whole step per signal; a touchpad
sends fractions. `push` accumulates the fractions, and once the magnitude passes one notch it
consumes one step and keeps the fraction under one notch. A delta bigger than a notch (a fast
wheel, a kinetic fling) drops its excess rather than replaying it over the next events
(gtk-4.22.4:gtk/gtkeventcontrollerscroll.c:390-460 describes the two unit styles). A step that
crosses the threshold inside the 30 ms window is dropped, so the config is never written faster
than it can be applied, and a burst cannot queue dozens of writes.

### Gestures, reversal, and the limit line

- `scroll-end` resets the accumulator. A wheel never sends one, so a **300 ms quiet gap** also
  starts a new gesture; both reset the remainder and the one-line flag.
- A direction reversal drops the old remainder before adding the new delta, as the brief asks.
- At the limits the controller checks `at_limit` **before** dispatching. `look.scale` is read
  directly (`WindowUi::look_scale`), not `Process::scale()`, which multiplies by `look.base`.
  `view.zoom-*` would fail quietly at the limit but the normal dispatch would log that failure
  per event (app.rs `log_outcome`), so the pre-check avoids the flood. At the limit one
  `zoom:` line is written per gesture, no command runs, and the event is still stopped so the
  view does not scroll.
- While a dialog owns the window, `Process::hotkeys_blocked` (`app.rs:5195`, which reads
  `Header::dialogs_open`) makes Ctrl+scroll return `Proceed`, exactly as the hotkeys are
  ignored; the accumulator is reset so a partial gesture does not leak into the next one.

### Deliberately unchanged

- **File chooser:** the portal picker never builds a `WindowUi`
  (`portal/picker.rs:5` says it has "a small view of its own"), and `picker_accepts`
  (`app.rs:5238`) does not list `view.zoom-in` / `view.zoom-out`. No controller was added there.
- **Keyboard Shortcuts editor:** Ctrl+scroll is not a key binding, so nothing was added.
- No new log line per ordinary step: only the at-the-limit line, once per gesture.

---

## Verification

```
PATH="$T:$PATH" scripts/check.sh
```

```
all checks passed
```

`cargo test --workspace` totals (2026-11-29): fm-agent 23 + socket 16, fm-cli 13, fm-core 561
(1 ignored), trash 6 (6 ignored), trash_browser 11 (11 ignored), fm-ui 579 (13 ignored) =
**1209 passed, 0 failed, 31 ignored**.

The nine new unit tests (`cargo test -p fm-ui zoom_scroll`):

- `a_wheel_notch_is_one_step_and_zero_is_none`
- `touchpad_fractions_add_up_and_keep_the_remainder`
- `a_direction_reversal_drops_the_old_remainder`
- `a_burst_emits_at_most_one_step_per_interval`
- `a_large_delta_drops_its_excess_instead_of_replaying_it`
- `the_limit_line_is_written_once_per_gesture`
- `touchpad_surface_units_are_ten_to_a_notch`
- `the_direction_maps_up_to_zoom_in_and_down_to_zoom_out`
- `the_scale_limits_stop_the_matching_direction`

All nine passed. The GTK plumbing is not unit-tested: it needs a real window and a real scroll
device, which the rules leave to Claude's live session. The real-GTK suite in `fm-ui` still
passed in full, so the new controller did not disturb the existing window tests. [observed]

---

## What needs a live session (Claude)

1. Ctrl+wheel up and down over the grid, the sidebar, the header and the preview: one step per
   notch, nothing under the pointer scrolls.
2. Ctrl+two-finger scroll on Kyle's laptop touchpad: smooth stepping, no several-steps-at-once
   jumps (the 30 ms limit and the 10-units-per-notch conversion are the two things to watch).
3. Plain scrolling everywhere is unchanged (the handler returns `Proceed` without Ctrl).
4. At 50% and 100% nothing more happens, and the log gets at most one `zoom:` line per gesture.
5. A file chooser dialog ignores Ctrl+scroll (no controller and no accepted command).

## Anything outside these files

None. P2az is independent of P2ax and P2ay; the work started from the current tree (P2ax head)
without touching their files.
## Claude's review (Nov 29)

Read the notes and the diff, including all of `zoom_scroll.rs`. As briefed:
- a capture-phase scroll controller on each main window, Ctrl only;
- wheel and touchpad normalised with GTK's ten-units-per-notch constant;
- one step per 30 ms, with the excess dropped rather than replayed;
- an at-the-limit check before dispatching, so the log isn't flooded;
- no effect while a dialog owns the window;
- the picker isn't touched.

No fixes. P2ay is committed now (c05ef85), so P2az was reviewed directly in the main folder,
which held only P2az's changes. `scripts/check.sh` exit 0: 1247 passed, 0 failed, 31 ignored
(P2ay's 1238 plus P2az's 9).

**Live run:** `/tmp/gimbal-p2az/run.sh`, with scratch settings so Kyle's own scale is never
changed.

**Kyle's live run (Nov 29):** passed.

## Follow-up: maximum scale doubled to 200% (Claude, Nov 29)

**Kyle:** "increase what the max scale is to double whatever the current max is." The top was 1.00,
so it is now 2.00.

- `fm-core/src/config.rs`: new `MIN_SCALE_HUNDREDTHS = 50` and `MAX_SCALE_HUNDREDTHS = 200`. They
  are now the only source for the range used by `stepped_scale`, the config check (range and the
  5% step) and `MIN_SCALE` / `MAX_SCALE`. **[read]**
- `command/catalogue.rs`: `view.set-scale`'s argument range now uses those constants instead of a
  literal 100. Opacity's `max: 100` is a different setting and was left alone. **[read]**
- `fm-ui/src/frame.rs`: `look_scale()`'s fallback is now `DEFAULT_SCALE` (1.0). Before, it used
  `MAX_SCALE`, which would have opened a window with no process at 200%. **[read]**
- `zoom_scroll.rs`'s `at_limit` reads `MAX_SCALE`, so Ctrl+scroll follows the new top without
  any change. **[read]**
- Tests: the zoom test now steps 1.00 → 1.05 and 1.95 → 2.00, and stops at 2.00. The command test's
  out-of-range values are 0.45 and 2.05. **[observed]**
- Gates: `scripts/check.sh` passed, with 1257 passed, 0 failed and 32 ignored. **[observed]**
- **Not done:** no layout was checked live above 100%. Live run: `/tmp/gimbal-scale200/run.sh`.

**Unrelated crash found while gating:**
- About 1 run in 30–40, the fm-core test binary segfaults.
- gdb caught it in `fileops::tests::every_native_operation_keeps_both_sides_scopes_and_undo_remembers_them`
  (`fileops/tests.rs:2452`). From there the path is `plan_trash` → `path_exists(Scope::Admin)` →
  `path_facts` → `gio::File::query_info` on an `admin://` URI, and it ends in GVfs's own client:
  `libgvfsdbus.so` → `g_mount_spec_to_dbus_with_path` → `g_variant_new_bytestring` → `strlen`
  on a bad pointer. This is gvfs 1.60.0-1ubuntu0.2. **[observed]**
- It predates this change: P2z (7457b94) added that code path, and the scale edit touches none of
  it. **[inferred]**
- The same `query_info` runs in the app whenever an administrator operation is planned, so the app
  could hit it too, rarely. **[inferred]**

**Follow-up (Nov 30): the crash is a GVfs race, and newer GVfs doesn't fix it.**
- **Cause.** Every `admin://` (and `trash://`, `smb://` …) `GFile` shares one interned `GMountSpec`
  per mount (`g_mount_spec_get_unique_for`, called from `client/gdaemonfile.c:119`). Its
  `g_mount_spec_unref` (`common/gmountspec.c:239`) drops the count to 0 *before* it takes the lock
  that removes the spec from the shared table. A second thread can find the spec in that table and
  take a ref in the gap. The first thread then frees it. The second thread's next use reads freed
  items, so `g_variant_new_bytestring` → `strlen` gets garbage. **[read]**
- **Upstream.** That code dates from 2007 and is the same on GVfs master today (fetched Nov 30)
  and in the newest release, 1.62.0. Ubuntu's 1.60.0-1ubuntu0.2 patches only backends. No upstream
  issue reports it directly; gvfs#446 (totem, `g_mount_spec_get` SIGSEGV on a worker thread) looks
  like the same race. Upgrading GVfs, on Ubuntu or on Gimbal OS, won't help. **[read]**
- **Reproduced.** A 25-line C program has 8 threads each do `g_file_new_for_uri("admin:///tmp/x")`,
  `g_file_get_uri`, unref, 200,000 times:
  - 5 of 5 runs crashed (SIGSEGV, or `malloc(): unaligned tcache chunk`);
  - with one `admin:///` `GFile` held for the whole run, 5 of 5 runs finished;
  - single-threaded, it finished. **[observed]**
- **Why it's rare in fm-core's tests.** Cargo runs tests on parallel threads. Several build and
  drop short-lived admin `GFile`s, and the crash needs two of them to cross in that gap. **[inferred]**
- **In the app.** It needs two threads making or dropping admin files at the same moment while
  nothing else holds one. **[inferred]**
- **Possible workaround (not applied).** All fm-core admin files come from `admin::gfile`. Keeping
  one `admin:///` `GFile` alive for the process stops the count from ever reaching 0, which closes
  the race. `trash://` has the same exposure (`fileops/trash.rs`, `fm-ui/src/trash.rs`). **[inferred]**
- **A GVfs fix, tested (Nov 30).** `gimbal-files-prompts/phase2/tools/gvfs-mountspec-unref-race.patch`
  drops the count inside the `unique_hash` lock, so a lookup can never ref a spec that is on its way
  out. It's 12 lines in `common/gmountspec.c`, and `git apply --check` passes on 1.60.0, 1.60.3,
  1.62.0 and master. **[observed]**
  - Built GVfs 1.60.0's client libraries in scratch, with no install, and loaded them through
    `LD_LIBRARY_PATH` (confirmed with `LD_DEBUG=libs`). The reproducer at 8 threads × 200,000:
    patched 10 of 10 clean; the same build with the patch removed, 5 of 5 SIGSEGV. **[observed]**
  - Not run: fm-core's own test loop against the patched library. **[observed]**

**Workaround applied (Claude, Dec 2).** Kyle: "apply the workaround."
- **New `fm-core/src/gvfs_hold.rs`.** It holds one `admin:///` and one `trash:///` `GFile` in
  process-wide `OnceLock`s for the life of the process. `hold_admin()`, `hold_trash()` and
  `hold_all()` return the held file. `gio::File` is `Send + Sync`
  (`gio-0.22.10/src/auto/file.rs:101-102`), so it can live in a `static`. **[read]**
- **Callers:**
  - `admin::gfile` (Admin scope), `TrashUri::file` and `GioTrash::root` call the matching hold
    before `gio::File::for_uri`, so fm-core, the CLI and the tests are covered without any
    startup call;
  - fm-ui's trash monitor holds the trash spec before building its own root;
  - the app's `main` and the picker's `portal::run` call `hold_all()` at startup, before any
    worker thread.
  - `GioTrash::root` is now `pub(crate)` so the test can use it. **[read]**
- **Why this closes the race.** `get_or_init` returns only after the held file exists, so every
  later file of that mount is made while the count is at least 1. The count can't reach 0, so
  `g_mount_spec_unref` never frees the spec. **[inferred]** The C reproducer showed the same with
  one held `admin:///` (5 of 5 clean, above). **[observed]**
- **Regression test:** `gvfs_hold::tests::many_threads_making_and_dropping_gvfs_files_do_not_crash`
  runs 8 threads × 50,000 rounds of `admin::gfile` + `uri()` and `GioTrash::root()` + `uri()`,
  in about 0.4 s. A second test checks that the held files are the two mount roots and are the
  same object on every call. **[observed]**
  - **The test catches the race.** The test process runs on `GDaemonVfs`. With the hold switched
    off for a moment (a scratch edit, since reverted), the stress test crashed 5 of 5 runs: 3
    SIGSEGV and 2 `malloc(): unaligned tcache chunk detected`. **[observed]**
  - With the hold on, it passed 10 of 10 runs. **[observed]**
- **Gates (1.95.0):** fmt, clippy `-D warnings`, the release build and `cargo deny` all pass.
  `cargo test --workspace`, run headless through `../gimbal-text/scripts/headless.sh`: 1,380
  passed, 0 failed, 42 ignored. **[observed]**
- **The old crash:** the whole fm-core test binary ran 40 times in a row with 0 failures. Before,
  it segfaulted about once in 30–40 runs. **[observed]**
- **Not covered:**
  - other GVfs schemes (`smb://`, `sftp://`, `mtp://`), which have a spec per mount. Only
    fm-ui's main thread makes those today (`app.rs` `mount_enclosing_volume`). **[inferred]**
  - The GVfs patch above is still the real fix; it hasn't been sent upstream.
