# P2bs: files Gimbal can't read or remove, found before a long job starts

Built by Claude on 2026-12-10 from `00462e7` (P2br), from Kyle's report the same day: Delete on
`/mnt/WD-Blue-SSD/01.) Cosmic OS Backup` (275 GB, ~96,000 root-owned entries) copied 199 GB into
the main Trash over nine minutes, then failed "Permission denied (os error 13)" and showed that
for four seconds. Kyle added Delete as Administrator and take ownership to the brief.

## What changed

### fm-core

- **`fileops/access.rs`** (new): the access check.
  - `Ids` from `/proc/self/status` (effective uid, gid, groups); `may(mode, owner, group, ids,
    want)` applies the owner, group or other triplet; root may do anything. **[read]** No new
    dependency: mode/owner from `std::os::unix::fs::MetadataExt`. ACLs, read-only mounts and the
    sticky bit are not modelled; the real call still reports them, by name.
  - `check_item(path, need, ids, cancelled)`: a walk with `symlink_metadata` (links never
    followed). `Need::Read` (copy), `Remove` (permanent delete), `ReadAndRemove` (move or delete
    that copies across drives). Counts files, folders and bytes; problems are an unreadable file,
    a folder that can't be listed or entered, a folder whose contents can't be removed, and the
    item's own folder locked. Keeps the first 5 paths and the owners.
  - `need_for`: copy → Read; move to another drive → ReadAndRemove (same drive: a rename, not
    checked); delete → ReadAndRemove only from another drive than the main drive's Trash (P2bm);
    permanent delete → Remove.
  - `check(plan, cancelled) -> Option<Blocked>`: user-scope Copy/Move/Trash/DeletePermanent
    only; `None` when nothing is in the way or the job is small (`worth_blocking`: more than
    1 GiB or more than 1,000 entries). Logs `access check: N item(s), E entries, B bytes, P
    problem(s) in K item(s)`.
  - `Blocked::choices()` (pure, tested): Let Me Open Them when every problem entry is the user's
    own; else Copy → Copy as Administrator; Move → Make Mine, or Copy Instead when the item's
    folder is locked; Delete → Make Mine (first: it can be restored from the Trash) and Delete as
    Administrator (Make Mine left out when the item's folder is locked); permanent delete →
    Delete as Administrator. No Make Mine on FAT/exFAT/NTFS (`filesystem_keeps_owners` on GIO's
    `filesystem::type`). Nothing as administrator for a guard-rail path. Skip Those when some
    selected items are fine.
  - Guard rails `admin_refusal` / `admin_refusals` (paths resolved first): `/`, every mount
    point's own root (`/proc/self/mountinfo`), anything in `/nix`, `/etc`, `/usr`, `/boot`, `/var`,
    `/root`, and `/home`, the home folder and anything containing it.
  - `name_denied` / `denied_message`: "couldn't read <path>: you aren't allowed to (it belongs
    to root)" in place of "Permission denied (os error 13)"; owner from `/etc/passwd`.
  - `add_owner_bits` (top-down; links left alone) and `with_owner_bits`.
- **`Request::TakeOwnership { paths, scope }`** and `Action::TakeOwnership`. `Scope::Admin`:
  `take_ownership_tree` through `admin://`, top-down: `set_attribute_uint32` of `unix::uid`,
  `unix::gid` (the user's primary group) and `unix::mode` (owner bits added) with
  `NOFOLLOW_SYMLINKS`; a link's own owner changes, its target never, and a link gets no mode.
  `Scope::User`: owner bits only (Let Me Open Them).
- **Permanent delete as administrator is now a tree delete**: `delete_tree_via`, bottom-up over
  `admin://` (before, one `GFile::delete`, which refuses a folder that isn't empty). Cancel stops
  between entries; a failure names its path.
- Both tree jobs count the entries first (`count_tree`; an unlistable folder counts as one) and
  report them through the progress's byte fields, so the bar and P2br's percent move per entry.
- **Copy as Administrator**: a `Copy` with `scope: Admin, target_scope: User` (already
  supported since P2z) now adds owner read/write (search on folders) to the copies afterwards.
- `copy_tree_with` names the file on a permission refusal (durable copy, GIO copy, listing).
- **[read]** GVfs 1.62.0 `daemon/gvfsbackendadmin.c:745` `do_set_attribute` passes
  `g_file_set_attribute` through to the local file as root, so `unix::uid`/`gid`/`mode` work
  over `admin://`; `do_delete` is `g_file_delete` (one entry).
- Commands `file.delete-as-admin` (paths), `file.take-ownership` (paths, `then` = trash | move |
  none, `to`) and `file.copy-as-admin` (paths, to): `Effect::System`, in `HANDLER_UI_ONLY` and
  `UI_ONLY_MENU_COMMANDS`, so the registry refuses the agent, the CLI and hotkeys, and they are
  never bindable. fm-agent's `check_request` checks TakeOwnership's paths like a delete's.

### fm-ui

- Worker: for the window's own jobs, after the conflict answers and before the space check,
  `access::check`; a blocked job ends with `WorkerEvent::AccessBlocked` and nothing written.
  Agent and CLI jobs aren't checked (they run and fail by name).
- `dialogs::ask_access`: title and body from `access_text` (pure): "Can't move “X” to the Trash",
  "95848 items in it belong to root, and you aren't allowed to read or remove them, for example
  “Documents/…/gimbal-gateb.raw”. Nothing was changed." Singular forms, the locked-folder
  sentence, the no-owners and guard-rail sentences. Buttons: Cancel (default), Show File, the
  choices; Delete as Administrator in the destructive style; wide layout.
- `dialogs::confirm_text` / `confirm_access` before Make Mine, Copy as Administrator and Delete
  as Administrator (Cancel default; the delete one destructive): sizes and counts ("At least …"
  when some folder couldn't be opened), "can't be undone (with Undo)", "You may be asked for your
  password."
- `Process::answer_access`: Show File → `nav_go_select` on the first problem; Skip Those → the
  same request over the clean items; Let Me Open Them → TakeOwnership (user) then the original
  job (`FileOps::submit_then`); Copy Instead → a user copy; the three administrator choices →
  their commands. `admin_file_command` checks the guard rails, mounts `admin://`
  (`ensure_admin_mount`: the desktop's polkit prompt) and queues the job; Make Mine queues the
  delete or move as a follow-up that runs only if every item was made the user's.
- A summary with failures stays on the status line until clicked (the click shows the details
  and gives the line back) or the next job starts, with a "Click for the details" tooltip.
- Paste of a file the user can't read used `admin://` even when it wasn't mounted, so planning
  called the file "the source is missing" (found in this live run; P2z behaviour). It now uses
  the administrator backend only once it is open this session; otherwise as the user.

### Changes from the brief

- Button labels "Let Me Open Them" and "Make Mine…" (the brief's "… and Continue" was cut off in
  a 640 px window). "Copy as Administrator…" and "Delete as Administrator…" as written.
- "You may be asked for your password", not "will be": GVfs keeps the administrator mount until
  logout (P2z), so the prompt comes once per login.
- The access walk is its own walk, not merged with the plan's size walk: the plan's sizes come
  from `tree_size` in `space_short`, which doesn't keep per-entry facts. 1,203 entries took
  29 ms here.
- Make Mine with some clean items selected runs the clean ones as their own job first.
- The administrator tree delete's rate over `admin://` is not measured: it needs Kyle's password.

## Verified

- **[observed]** `scripts/check.sh` in the `rust-gtk.nix` shell: fmt, clippy `-D warnings`,
  tests on `headless.sh: private Broadway`, release build, `cargo deny`: "all checks passed",
  1467 tests, run again after the paste fix with the same result.
- New tests: `fileops::access::tests::*` (15: triplets, `/proc` parsing, threshold, needs,
  choices, guard rails, a link into `/etc`, mount unescaping, passwd, messages, owner bits, the
  walk with an unreadable file / locked folders / locked parent / cancel, the 5-path cap, FAT
  types); `fileops::tests::a_tree_delete_goes_bottom_up_and_never_follows_a_link`,
  `a_tree_delete_stops_on_cancel_and_names_a_failure`,
  `taking_ownership_goes_top_down_adds_owner_bits_and_leaves_link_targets` (a mode-055 folder is
  opened before its children are visited), `take_ownership_as_the_user_only_adds_owner_bits`,
  `a_copy_of_an_unreadable_file_names_it` (the tree routines run through `Scope::User`; only the
  URI differs for `Scope::Admin`); `command::tests::the_blocked_job_administrator_commands_are_
  ui_only_and_unbindable`; `fileops::dialogs::tests::the_blocked_dialog_says_who_owns_what_and_
  that_nothing_changed`, `the_confirmations_name_sizes_owners_and_the_password`,
  `every_choice_has_a_label_and_a_distinct_response`.
- **[observed] Live run** on a private Broadway display (:45), private bus, scratch
  `XDG_CONFIG/STATE/CACHE_HOME` under `/tmp/gimbal-p2bs/live`, `XDG_DATA_HOME` (the Trash) under
  `~/.cache/gimbal-tests/p2bs-live`, a 1,201-file tree on `/dev/shm` (another filesystem, so
  Delete takes P2bm's copy path) with one mode-000 file:
  - Move to Trash → dialog "Can't move “tree” to the Trash / 1 item in it is set so that you
    can't read or remove it, for example “secret.txt”. Nothing was changed." with Let Me Open
    Them, Show File, Cancel. Log: `access check: 1 item(s), 1203 entries, 4900 bytes, 1
    problem(s) in 1 item(s)` and `job 1 … didn't start … nothing was written`; the scratch Trash
    wasn't even created.
  - Show File → `tree` opened with `secret.txt` selected.
  - Let Me Open Them → `finished job 2 (take ownership of 1 item(s)): made yours`, `job 2 done;
    starting trash 1 item(s)`, the re-check found 0 problems, `trashed …/tree`; in the scratch
    Trash `secret.txt` is mode 600 and `sub` holds all 1200 files; `/dev/shm` no longer has it.
  - Copy + Paste of a small mode-000 file in its own folder → "Copied 0 of 1: 1 failed" still
    on the status line after 6 s; a click opens "couldn't read …/locked.txt: you aren't allowed
    to"; no partial copy left.
  - Afterwards `pgrep -x gtk4-broadwayd` printed nothing; app, display and bus stopped by PID;
    the scratch folders removed.
- **Not checked live, on purpose:** the three administrator choices past their confirmation.
  `ensure_admin_mount` would start the system polkit prompt, which shows on Kyle's real desktop,
  and root-owned scratch files can't be made without `sudo`.

## Kyle's hand checks

1. Delete `/mnt/WD-Blue-SSD/01.) Cosmic OS Backup`: the dialog appears within a few seconds,
   naming root and a file inside; Make Mine… is listed before Delete as Administrator….
2. Either choice: Gimbal's confirmation with the size and counts → your password in the
   desktop's prompt (once per login) → progress with a percent.
   - Make Mine… makes everything kyle's, then moves the folder to the Trash (it needs about
     275 GB free on the main drive; P2bl's warning checks that).
   - Delete as Administrator… removes it for good; the WD-Blue-SSD bar drops about 275 GB.
   - Please note how long either takes: the entry rate over `admin://` isn't measured yet.
3. Copy the backup's root-owned `Downloads` to a scratch folder: Copy as Administrator… → the
   copy belongs to kyle; the original is still root's.
4. Cancel at the password prompt: "Administrator access was not granted. Nothing was changed."

## Released

**[observed]** Released as **Gimbal Files 0.3.1** on Dec 10, 2026 with P2bq, P2br and P2bs: tag
`v0.3.1` at a7bd08a (`scripts/check.sh` passed on it, 1467 tests), gimbal-nix main = stable =
89e54f4 ("What's new" section added), and Kyle's whole system built from it without switching
(`gimbal-files-0.3.1` in the closure). Not on any ISO. The hand checks above are still open.
