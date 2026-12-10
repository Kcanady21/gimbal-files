# P2bt: the administrator choices in one step, counting shown, half the cores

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

## Part 2: Make Mine and Copy as Administrator (Kyle: "apply the same fix … first")

Built the same day, before any release, so the first commit's `admin-delete` never shipped.

- **One helper session per job** (`fileops/admin_helper.rs`, renamed from `admin_delete.rs`):
  `pkexec gimbal-files-cli admin-session` starts at the job's first administrator step (the one
  password prompt) and takes `Order`s on stdin, one per line: `delete HEX`, `own HEX`,
  `copy HEX HEX` (paths as hex bytes, so any name fits). Each order ends with `finished`. Files
  keeps the session for the rest of the job and closes its stdin at the end. `cancel` stops the
  running order between entries and ends the session; a closed stdin lets the orders already sent
  finish. A dismissed prompt (pkexec 126/127) fails that order and every later one in the job
  with "the administrator password wasn't given, so nothing was changed", without asking again.
- **Make Mine** (`tree::own_tree`): `lchown` to the pkexec user and their primary group, owner
  read/write (and search on folders) added, links' own owner only, on half the cores, never on
  another drive, same guard rails as delete. `TakeOwnership` with the administrator scope only
  comes from the dialog, so it always uses the helper; P2bs's `take_ownership_tree` is gone.
- **Copy as Administrator** (`tree::copy_tree_owned`): `Request::Copy` gained `helper: bool`
  (true only from the dialog; an administrator tab's copies keep GVfs). Files plans and resolves
  conflicts as before (Replace trashes the existing target as the user, Keep Both picks a free
  name), then the helper copies each item to its new name: folders first, files with the
  kernel's copy (`io::copy` → `copy_file_range`, in 64 MiB pieces for progress and Cancel), links
  as links, devices/pipes/sockets left out and named, modification times kept, every copy given
  to the user with owner bits added. It refuses a target that exists, that isn't directly inside a
  folder the user owns, or that is in a system folder. Files still flushes the drive once per item
  afterwards (P2bn). The bar uses the helper's byte total (sizing the sources as the user first
  would count unreadable folders short).
- No `admin://` mount before these jobs any more (it was a second prompt).
- Copies themselves stay one file at a time; the listing before them uses half the cores.

Verified (part 2):
- **[observed]** `scripts/check.sh`: 1484 tests, "all checks passed".
- New tests: `admin_helper::tests::*` (order and line round trips with a name holding a space,
  a new line and a non-UTF-8 byte; copy refusals; a session running own → copy → refused delete
  of `/etc` → delete in turn; a `cancel` before anything ran), `tree::tests::make_mine_…`,
  `tree::tests::copy_as_admin_…` (9 MiB file, link, mode `0440` → `0640`, kept mtime, existing
  target refused, stop), `fileops::tests::the_admin_helpers_lines_drive_the_bar_and_its_answer`
  (one fake helper answering four orders) and `a_dismissed_password_prompt_changes_nothing_and_isnt_asked_again`.
- **[observed]** The release `gimbal-files-cli admin-session` run as Kyle's user on a scratch
  tree of 100,000 one-byte files plus a 2 GiB file: Make Mine 0.22 s, copy 1.42 s (`cp -a`
  1.12 s; big file byte-identical, 100,001 files), delete 0.69 s. The first version fsynced every
  copied file and took 381 s for the same session; the per-file fsync was removed (Files flushes
  per item).

## Kyle's hand check (with his password)

Delete as Administrator on the backup, as above. Make Mine and Copy as Administrator on a
root-owned scratch folder (`sudo mkdir /mnt/WD-Blue-SSD/test && sudo touch …`): one prompt each,
"Counting…", a moving bar, the copies yours.

## Part 3: the prompt in plain words (Kyle: "Add the polkit action so the prompt reads plainly")

Built after 0.3.2 (Dec 10). Without an action of its own, pkexec showed polkit's generic prompt
naming `/nix/store/…/gimbal-files-cli admin-session`.

- `packaging/polkit/io.github.kcanady21.GimbalFiles.policy`: action
  `io.github.kcanady21.GimbalFiles.admin`, message "Gimbal Files needs your password to delete,
  take over or copy files that belong to another user.", `auth_admin` (asked every time, nothing
  remembered: the helper runs as root), `exec.path` = the helper, `exec.argv1` = `admin-session`
  so any other `pkexec gimbal-files-cli …` still gets the generic prompt.
- `flake.nix` installs it to `$out/share/polkit-1/actions/` and replaces `/usr/bin/` with
  `$out/bin/`, the same file Files runs (`helper_program()`: the folder of `/proc/self/exe`,
  which is `$out/bin/.gimbal-files-wrapped`). Gimbal Text's save helper ships its policy the
  same way. NixOS links `share/polkit-1` from system packages, so no gimbal-nix change.
- **[observed]** `xmllint --noout` passes; `nix build .#gimbal-files` puts the policy in the
  package with `exec.path` = `/nix/store/09lfng3j…-gimbal-files-0.3.2/bin/gimbal-files-cli`
  (that file exists); pkexec 128 understands `exec.path` and `exec.argv1` (read from its binary).
- Kyle's check after updating: `pkaction --action-id io.github.kcanady21.GimbalFiles.admin
  --verbose` lists it, and Delete as Administrator's prompt shows the message above.

## Released

**[observed]** Released as **Gimbal Files 0.3.2** on Dec 10, 2026 (Kyle: "Release 0.3.2"): tag
`v0.3.2` at b5ee22c (`scripts/check.sh` passed on it, 1484 tests), gimbal-nix main = stable =
b5205cd (CHANGELOG section added, plus the missing "Gimbal OS 412865d." / "465151d." lines),
Kyle's whole system built from it without switching (`gimbal-files-0.3.2` in the closure with
`gimbal-files-cli` beside it), package cache refreshed (gimbal-cache bf46b9a, `nix store verify`
passed). Not on any ISO. The hand checks above are still open.

## Released (part 3)

**[observed]** Released as **Gimbal Files 0.3.3** on Dec 10, 2026 (Kyle: "Release 0.3.3"): tag
`v0.3.3` at 8bc4a0a (`scripts/check.sh` passed on it, 1484 tests), gimbal-nix main = stable =
16464e2 (CHANGELOG section, plus "Gimbal OS b5205cd." under 0.3.2), Kyle's whole system built from
it without switching (`gimbal-files-0.3.3`, its policy in `sw/share/polkit-1/actions` naming its
own `bin/gimbal-files-cli`), package cache refreshed (gimbal-cache b963426, `nix store verify`
passed). Not on any ISO. The prompt itself is Kyle's check after updating.
