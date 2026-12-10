# P2br: a percentage beside the progress bar, and drive bars that keep up

Built by Claude on 2026-12-10 from `c23e26d` (P2bq), from Kyle's two requests the same day.

## Why the drive bars were stale

- **[read]** `Volumes::ensure_usage` returns early on a `Ready` record, so a drive's usage was
  read once. Only GIO's `mount-changed` (`mark_usage_changed`) threw a record away, and moving or
  deleting files never sends it. The bars changed only after a restart.

## What changed

**Percentage** (`fileops/progress.rs`, `fileops/mod.rs`, `content.rs`, `trash.rs`, `look/css.rs`):
- `progress::percent(progress)`: the bar's fraction as a whole percent, rounded down (never
  "100%" before the end), empty while there is no total (no byte total and no item count).
  `ProgressView.percent` carries it.
- `fileops::percent_label()` / `set_percent()`: a label after the bar, before Cancel, in both
  progress rows (the folder page and the Trash page). `width_chars(4)`, right-aligned, hidden when
  empty, accessible description = its text. CSS `.gl-progress-percent` in the shared look module:
  same size and colour as the row label plus `font-feature-settings: "tnum"`.
- The widget helpers live in `fileops/mod.rs`, not `progress.rs`, which stays pure text.

**Drive usage** (`volumes/mod.rs`, `fileops/mod.rs`):
- `Volumes::refresh_usage()`: re-reads every drive whose usage is `Ready`, without clearing the
  numbers on screen. The record gets a new generation and a cancellable (that marks "being
  re-read"; a second refresh skips it). The same four-query cap and 32-job queue apply;
  `pump_usage` now also runs a queued re-read.
- `finish_usage`: for a re-read, new numbers replace the old and notify the sidebars once (and log
  `usage changed for <root>: old -> new`); the same numbers, or a failure, keep the old value and
  notify nothing.
- When a file job finishes (done, cancelled or failed): `refresh_usage()`. During a job: every
  progress event calls `refresh_usage_throttled(JOB_USAGE_REFRESH)` (2 s; pure `refresh_due`).
- Every 30 s (`IDLE_USAGE_REFRESH_SECS`, counted on the existing 5 s `mountinfo` poll), while a
  sidebar is listening (a window is open): `refresh_usage()`, to catch other programs' changes.
- **Different from the brief:** every drive is re-read, not only the drives the job touched.
  Mapping each request kind (copy, move, trash to the main drive, extract, compress, restore,
  resume …) to its drives would be more code for no visible gain: a re-read is one
  `query_filesystem_info` per drive, and unchanged drives repaint nothing.

## Verified

- **[observed]** `scripts/check.sh` in the `rust-gtk.nix` shell: fmt, clippy `-D warnings`,
  tests 1443 passed (on `headless.sh: private Broadway (pid 260974, :40)`), release build,
  `cargo deny` ok, "all checks passed".
- New tests: `fileops::progress::tests::the_percent_rounds_down_and_waits_for_a_total`,
  `volumes::tests::a_usage_refresh_keeps_the_numbers_until_new_ones_arrive` (old numbers stay
  while re-reading, no second query, same numbers → no repaint, new numbers → one repaint, failure
  keeps the last numbers), `queued_usage_refreshes_respect_the_four_query_cap`,
  `a_throttled_refresh_runs_at_most_once_per_interval`.
- **[observed] Live, private Broadway (:44)**, scratch `XDG_*` under `/tmp/gimbal-p2br/live`:
  copied a 1 GiB file from `/dev/shm` (RAM, so real bytes land on the main drive) into
  `/tmp/gimbal-p2br/live/dest` with right-click Copy / Paste. Log: a re-read 90 ms into the job,
  then at the end `usage changed for /: (…, 728120922112) -> (…, 727043231744)` (about 1.08 GB
  less free), and the 30 s tick at 30.2 s re-read 6 drives with no change and no repaint. The copy
  took 0.6 s, under the row's 0.5 s reveal, so the row didn't show. Broadway then aborted twice on
  tab switches (`broadway-output.c:458`, the known Broadway bug).
- **[observed] Live, private headless Mango + grim** (real rendering): Files in the scratch
  folder, local automation on in the scratch config only, a 30,000-file copy started with
  `gimbal-files-cli run --window … --wait file.copy`. Screenshots 0.2 s apart show the row as
  "▬▬ 26%  Cancel", then "67%", then the summary. The log shows re-reads at 2 s intervals during
  the 5.7 s job and `usage changed for /` three times.
- Afterwards: app, Mango, bus and Broadway stopped by PID, `pgrep -x gtk4-broadwayd` empty,
  `/dev/shm/gimbal-p2br-src` and the copies removed, and the test instance's leftover
  `/run/user/1000/gimbal-files/agent.sock` removed (nothing was listening; the app clears a stale
  one on start anyway).

## Kyle's hand check

Move a big folder between two of your drives: both bars change while it runs and right after,
without reopening Files, and the row shows the percent climbing.

## Released

**[observed]** Released as **Gimbal Files 0.3.1** on Dec 10, 2026 with P2bq, P2br and P2bs: tag
`v0.3.1` at a7bd08a (`scripts/check.sh` passed on it, 1467 tests), gimbal-nix main = stable =
89e54f4 ("What's new" section added), and Kyle's whole system built from it without switching
(`gimbal-files-0.3.1` in the closure). Not on any ISO. The hand checks above are still open.
