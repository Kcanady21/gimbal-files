# P2bn: interrupted jobs: resume, and safety when the computer shuts off

Brief: `../gimbal-files-prompts/phase2/P2bn-resume-and-power-loss.md` (Kyle, Dec 9: "it should
include resume and a protection mechanism for if the computer shuts off"). Built by Claude with
P2bl on Dec 9.

## What changed

### Copies reach the disk before anything depends on them (`fileops/durable.rs`)

Before this, GIO's copy returned with the data still in memory, and a move or delete between
drives removed the originals right after. A power cut in those seconds could leave an empty copy
and no original. Now every regular file of the user's own (Scope::User) works like this:
- it's written to **`.<name>.gimbal-part`** in 8 MiB chunks, with progress and a cancel check
  per chunk;
- it gets the source's metadata (`copy_attributes`, ALL_METADATA, as before);
- it's **placed** under its final name with a hard link and an unlink, which never replaces
  anything (or a checked rename where there are no hard links).

Flushing:
- **Files of 1 MiB or more** are flushed (`sync_all`) before they're placed.
- **Smaller files** aren't flushed one by one. [observed] On Kyle's NVMe (btrfs), 10,000 files
  of 4 KiB took **0.47 s** plain, **78.7 s** with a flush per file, and **0.36 s** with one
  `sync --file-system` at the end.
- So each top-level item's filesystem is flushed once (`durable::flush`, `sync
  --file-system`) before the job records it as copied, and before any original is removed. If
  `sync` can't run, every file is flushed one by one instead.

The flush points:
- a copy's item, before it's recorded done;
- a move between drives, before `copied`;
- a delete from another drive, before its copy enters `Trash/files` and again after;
- a restore or undo across drives, before the trash entry goes.

A cancel or failure removes the partial file. Only a killed process leaves one.

**A delete from another drive** (P2bm) copies into **`Trash/.gimbal-part/<name>`**, then renames
it into `Trash/files/<name>`. The Trash page never lists a half-copied item. The `.trashinfo`
reservation is still written first, with O_EXCL; GVfs ignores a `.trashinfo` whose `files/`
entry doesn't exist.

Administrator locations keep GIO's copy.

### The job journal (`fileops/journal.rs`)

One TOML file per job in `$XDG_STATE_HOME/gimbal-files/jobs/` (`toml_edit`, no new dependency):
- written with `save_atomic` (temp file, fsync, rename) before the job starts and at every
  item's change of state: `pending → copying → copied → removing → done`, or `failed` /
  `skipped`;
- it holds the request kind, the destination, and per item: the source, the final target,
  the size and mtime at plan time, and a delete's trash names (entry, `.trashinfo`,
  staging);
- paths are percent-encoded byte by byte, so non-UTF-8 names survive;
- steps that won't run (refused, skipped) are recorded as `skipped`, so a resume never touches
  them;
- the file is removed when the job ends in the process (finished, failed or cancelled). Only a
  stopped process leaves one.
- Journal ids carry the process's PID and start time, so after a reboot a reused PID can't hide
  an interrupted job.
- A journal that doesn't parse is renamed `.toml.bad` and logged.
- The window's worker turns journals on (`FileOperations::with_journal_dir`). Tests and the CLI
  have none, and `#[cfg(not(test))]` keeps fm-ui's tests out of Kyle's real state folder.

### Resume and Clean Up (`Request::ResumeJob`, `Request::CleanUpJob`)

**Resume**, per item that isn't finished:
- **copy**: `copy_tree_with(resume)`:
  - existing folders are reused;
  - a big file (1 MiB or more) under its final name with the source's size is kept;
  - a small one is copied again, since it may not have been flushed;
  - a `.gimbal-part` continues from its length after its last 1 MiB matches the source's (it
    starts over otherwise);
- **move**: in `pending` / `copying`, the copy continues, then it's flushed and recorded
  `copied`. In `copied` / `removing`, the checked removal runs again (originals already removed
  are fine);
- **delete from another drive**:
  - with no `Trash/files` entry yet, the staging copy continues, then the removal runs;
  - if the original is gone but the staging copy exists, the copy was complete and only its
    move was lost, so the staging copy is moved into the Trash;
  - an entry already in `Trash/files` goes straight to the removal.

**Clean Up** removes only Gimbal's own leftovers, for items in `copying`:
- `.gimbal-part` files in the target;
- folders under the target left empty;
- a delete's staging copy (its partial file included) and unused `.trashinfo`.

Originals, finished copies, and entries already in `Trash/files` stay. Then the journal goes.

Neither request is a catalogue command. Only the window builds them from its question
(`fm-agent::protect` passes them; `check_steps` checks their items).

### At launch, closing, and shutdown (fm-ui)

- **At launch**, a second after the windows are up, each interrupted job is offered one at a
  time:
  - **"A copy to “dest” was interrupted"** (or "A move to the Trash was interrupted"…);
  - body: `N of M items finished; not yet: “a”, “b”. Resume finishes it. Clean Up removes its
    unfinished copies; it never touches your originals or finished copies.`;
  - answers: **Resume** (default), **Clean Up**, **Leave It** (asked again next launch).
- **Keep Running** (P2bl's close question):
  - the window closes and the application is held (`ApplicationHoldGuard`);
  - when the queue empties, a notification ("Gimbal Files": the job's summary) is sent, and the
    app quits if no window was opened meanwhile.
- **Shutdown waits**: while a job runs, a logind **delay** inhibitor for `shutdown`
  (`who = "Gimbal Files"`, `why = "<verb> files"`) is held. It's released when the queue
  empties, or at once on `PrepareForShutdown(true)`, since the journal is already current.
  - The lock is the fd in a `gio::UnixFDList` we keep; dropping the list closes it, so there's
    no `unsafe`.
  - `take` returns `None` under `cfg!(test)`.
  - *Differs from the brief:* shutdown only, not sleep (a job continues after sleep, so there's
    nothing to protect).
  - *Not checked:* whether Noctalia's power menu waits for or shows it. With "delay", logind
    waits at most `InhibitDelayMaxSec` (5 s) either way.

## Differs from the brief

- **A dialog, not a banner:** the interrupted-job question is an `adw::AlertDialog` like the
  app's other questions, and has no Details… button (the body names up to three items).
- **No commands:** there are no `jobs.interrupted` / `jobs.resume` / `jobs.clean-up` commands
  yet. That keeps the command catalogue and its agent rules unchanged. Say if agents should see
  interrupted jobs.
- Only copies, moves and deletes of the user's own files are journaled. Extract, compress,
  restore and undo aren't. A restore or undo across drives still flushes before it removes the
  trash entry.

## Tests

- `durable::tests`:
  - hidden names;
  - the 1 MiB tail check (a match continues; zeros from a lost write start over; a partial
    longer than the source starts over);
  - placing never replaces a file.
- `journal::tests`: a round trip with odd names, progress counts, listing (this process's own
  job left out, another's listed, a broken one set aside).
- `tests/interrupted.rs`: child processes stopped by `std::process::exit` (no cleanup, no core
  dump) partway through, then another child resumes or cleans up:
  - a 200 MiB copy stopped at 60 MiB leaves only `.big.bin.gimbal-part` and the journal; Resume
    gives identical bytes;
  - a 120 MiB delete stopped at 40 MiB: the Trash lists nothing; Clean Up empties staging and
    info and leaves the original; Resume puts it in the Trash and removes the original;
  - a move recorded as `copied`, and one as `removing` with part of its source gone: Resume
    finishes both;
  - a folder copy stopped partway: Clean Up leaves no partial files, and whatever stays is
    byte-identical to the source.
- fm-ui `dialogs::tests::an_interrupted_job_says_how_far_it_got`, plus P2bl's three.
- **`scripts/check.sh` passes:** fmt, clippy, **1,405 tests** on the private Broadway display
  (fm-core 692 + 5 + 6 + 11, fm-ui 639, the rest 52), the release build and `cargo deny`. The
  build shell needs `gtk4.out` (gtk4-broadwayd) and `poppler-utils` (the PDF tests).

## Live checks (Claude, Dec 9) [observed]

These ran in a scratch app (release build) on a private Broadway display (`:47`, built-in
browser), with a private session bus started with the scratch XDG dirs, scratch `XDG_*` under
`/tmp/gimbal-p2bn-live`, and the "other drive" at `/dev/shm/gimbal-p2bn-live`. The app was killed
by PID with SIGKILL by a watcher on the partial file's size.

1. **A 2 GiB copy killed at 587 MB.** `dest/` held only `.big.bin.gimbal-part` (587202560
   bytes), and the journal said `copying`.
   - Relaunching showed "A copy to “dest” was interrupted / 0 of 1 items finished; not yet:
     “big.bin”".
   - **Resume** continued from the partial (the first progress line was 939 MB), and `cmp` found
     the files **identical**. The journal was gone.
2. **An 8 GiB delete, closing during it.** The close question appeared; the job finished before
   it was answered, so the app closed normally.
3. **A 24 GiB delete, closing during it, then Keep Running.** The log showed `the last window
   closed; job 1 keeps running in the background`, then 3 s later `the background job finished:
   Moved 1 item to the trash`, and the app exited. `shutdown waits for the job: Trashing files`
   and `shutdown no longer waits` were logged around it. That was the real system logind's
   delay inhibitor for those seconds; none was left after (`systemd-inhibit --list`).
4. **A 1 GiB delete killed at 360 MB.** `Trash/files` was empty, `Trash/.gimbal-part/` held the
   partial copy, `info/del.bin.trashinfo` held the reservation, and the original was intact.
   Relaunch → "A move to the Trash was interrupted" → **Clean Up**: staging and info were empty,
   the original was untouched, and the journal was gone.

Broadway notes: Ctrl+C/V didn't reach the app through the browser pane (the right-click menu
was used), and a popover click sometimes needs the pointer to move first. Once, `gtk4-broadwayd`
itself hit `broadway-output.c:458` and took the scratch app down (no job ran). These are
Broadway's own problems, not the app's.

**Not checked live:** a real power cut (the kills take the same code path; Kyle can try one with a
USB stick if he wants), and Noctalia's power menu while the inhibitor is held.

## Released

Dec 9 as Gimbal Files 0.2.2 (`8f81b3f`, tag `v0.2.2`; Kyle: "Go ahead and release Gimbal Files
0.2.2"), with P2bl. gimbal-nix main=stable=`0047d11`. Kyle's system built with it without
switching (`gimbal-files-0.2.2` at `lzpy6wyz…`). No signed tarball or `.deb`: from this
release on, Gimbal Files is Gimbal OS / NixOS only (Kyle, Dec 9; CLAUDE.md's Focus). The cache
wasn't published (the signing key isn't on the new install).
