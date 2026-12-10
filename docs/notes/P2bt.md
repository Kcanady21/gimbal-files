# P2bt: Delete as Administrator in one step, counting shown, half the cores

Built by Claude on 2026-12-10 from `b785820` (0.3.1 notes), from Kyle's report the same day.

## Kyle's report

After updating to 0.3.1, deleting `/mnt/WD-Blue-SSD/01.) Cosmic OS Backup` (about 100,000
entries, some owned by root) through Delete as Administrator sat at "Deleting Permanently 0 of 0"
for over ten minutes and asked for his password every five minutes. He asked for all three fixes,
and for large file jobs to use at most half the CPU.

## Why (observed on his desktop, read-only)

- **[observed]** `~/.local/state/gimbal-files/logs/gimbal.log`: job 2 planned at 09:55:13
  ("decisions ready"), then no progress line and no finish. The job thread was in
  `poll_schedule_timeout` (a synchronous GVfs call); `gvfsd-admin` gained about 1 s of CPU in 10
  minutes.
- **[read]** P2bs's `delete_tree_via` counted the tree first (`count_tree`: one `admin://`
  `query_info` and one `enumerate_children` per entry), with no report until the count ended, so
  the bar said "0 of 0". Then it deleted entry by entry over `admin://` too.
- **[observed]** `org.gtk.vfs.file-operations` is `auth_admin_keep` (5 minutes); gimbal-session's
  log shows "authorized as kyle" at 09:55:13, 10:00:19 and 10:05:27: one prompt per five minutes
  of the job.
- Kyle asked me to stop it: SIGTERM to his Files (pid 354960). The log says "job 2 interrupted at
  shutdown: 0/? bytes", so it was still counting and nothing had been deleted.

## What changed

- **One administrator step** (`fm-core/src/fileops/admin_delete.rs`, `fm-cli`):
  `gimbal-files-cli admin-delete -- PATH...` is a helper Files runs as
  `pkexec <dir of this program>/gimbal-files-cli admin-delete -- PATH`: one password prompt per
  job (`org.freedesktop.policykit.exec` is `auth_admin`, no keep), no `admin://` mount first, and
  the plan checks the item's existence directly instead of over `admin://`. The helper:
  - refuses what the window refuses (`access::admin_refusal`: `/`, system folders, `/home`, the
    home folder and its parents, drive roots), judged against the home of `PKEXEC_UID`;
  - never enters another drive inside the folder (`one_drive`), never follows a link;
  - prints `counting N`, `deleting D T`, `failure …`, `refused …`, `finished D F C` lines
    (`HelperLine`, round-trip tested); Files maps them onto the bar;
  - stops between entries when its stdin says `cancel` or closes (Cancel in Files, or Files
    going away);
  - pkexec's 126/127 with no output → "the administrator password wasn't given, so nothing was
    deleted".
- **Only the "Can't delete…" dialog's choice uses it.** `Request::DeletePermanent` gained
  `helper: bool`: `file.delete-as-admin` sets it; an administrator tab's own Delete keeps the GVfs
  route (`delete_tree_via` over `admin://`), because the helper's guard rails would refuse
  `/etc` and the like, which an administrator tab exists to change.
- **"Counting… 12,345 items"** (`Progress.counted`, `Reporter.counted`,
  `progress::progress_label`, `grouped`): shown while a folder is being counted, by the helper,
  by the user's own tree deletes and by Make Mine's count (every 200 entries); the percent is
  hidden meanwhile. With nothing known yet the row says "Deleting permanently…" instead of
  "0 of 0".
- **Half the cores** (`fm-core/src/fileops/tree.rs`): `worker_threads()` = cores / 2, at least 1
  (12 on this desktop). `list_tree`, `delete_tree` (files first, then folders deepest first, each
  depth on all threads) and a generic `walk_parallel` used by the P2bs pre-start check
  (`access::check_item`; its example paths are now sorted by path). The user's own permanent
  deletes (P2bm's no-room choice) use `delete_tree` with progress instead of
  `fs::remove_dir_all`.
  - **Not** copies or moves: they are limited by the drive, several writers on one drive slow
    a hard disk or SATA SSD down, and P2bn's resume journal is per file in order.

## Verified

- **[observed]** `scripts/check.sh` (rust-gtk.nix shell): fmt, clippy `-D warnings`, 1481 tests,
  release build, `cargo deny`: "all checks passed".
- New tests: `tree::tests::*` (thread count, same listing on 1 or 8 threads, parallel walk visits
  each entry once and stops, delete removes everything and never follows a link, names a
  `Permission denied` and keeps going, stops when told), `admin_delete::tests::*` (line round
  trip, passwd home, refusals including the backup path allowed and its drive root refused, the
  helper deleting 52 entries, a `cancel` input), `fileops::tests::the_admin_helpers_lines_drive_the_bar_and_its_answer`
  (helper lines → bar, failures "(and 1 more)", refusal, exit 126, cancelled), the two P2bs tree
  tests now on `delete_tree_reporting`, `progress::tests::counting_and_getting_ready_replace_zero_of_zero`,
  `fm-cli` `admin_delete_takes_raw_paths_after_the_dashes`.
- **[observed]** Helper run directly as Kyle's user (no pkexec) on a 100,101-entry scratch tree in
  `/tmp/gimbal-p2bt`: `counting 100101`, 36 `deleting` lines, `finished 100101 0 0`, exit 0,
  0.75 s. `rm -rf` on an identical tree: 0.67 s. On this btrfs NVMe the filesystem, not the
  processor, limits deletes: the threads don't make a delete faster than `rm` here. The gain over
  0.3.1 is the one step (0.3.1 was still counting after 10 minutes).
- **[inferred]** The parallel walk helps most when the folder isn't in memory yet (an SSD answers
  several reads at once); I couldn't drop the page cache without root to measure that.

## Kyle's hand check (needs his password)

1. Update, open Files, try the backup folder's Delete again, choose Delete as Administrator:
   one password prompt (pkexec's; its text names the helper's path), "Counting… N items", then
   the bar with a percent, then the summary. The WD-Blue-SSD bar drops.
2. Cancel one part-way (on another scratch folder): it stops within a moment.
3. An administrator tab's Delete still works as before.

## Follow-ups (not done)

- The pkexec prompt names `/nix/store/…/gimbal-files-cli`. A gimbal-nix polkit action for the
  helper (with `org.freedesktop.policykit.exec.path` and a plain message) would make it read
  "Gimbal Files needs your password to delete…".
- Make Mine and Copy as Administrator still go entry by entry over `admin://` (they now show
  "Counting…", but stay slow and re-prompt every 5 minutes on big folders). The same helper
  pattern would fix them.
