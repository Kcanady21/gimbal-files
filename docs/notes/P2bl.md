# P2bl: full drives, the trash folder, and closing during a job

Brief: `../gimbal-files-prompts/phase2/P2bl-full-drive-and-stopped-copies.md`. Built by Claude on
Dec 9 (Kyle: "Yes, build both"), together with P2bn, on top of P2bm (0.2.1). P2bm changed
what a Replace does on another drive, and P2bn extended the close question. Both are reflected
below.

## What changed

**Free space before a copy or move** (`fm-core/src/fileops/space.rs`) [read]:
- `needed_bytes` counts, after the conflict answers:
  - Skip and refused items count nothing;
  - a move within one filesystem counts nothing (it's a rename);
  - KeepBoth counts in full;
  - a Replace counts in full. Its old target frees its size on the target drive when it goes
    to the Trash on another drive (P2bm). When it stays on the main drive, nothing is freed and
    `replaced_stays` is set.
- `space_short` compares the total with `filesystem::free` of the target, using the margin
  `trash_fits` (the larger of 1 GiB and 1%; one constant pair, shared with P2bm's no-room
  check). There's no check when the free figure is unknown. Log: `space check: needs X, free
  Y[, short Z]`.
- The worker runs it after the decisions and before execution
  (`fm-ui/src/fileops/worker.rs`):
  - the window's jobs send `SpaceShort` and wait for `ConfirmSpace` or `Cancel`;
  - agent and CLI jobs go ahead, with a log line ("the target drive may not have room").
- The dialog: **"Not enough space on “<volume>”"**: `This copy needs about X; Y is free.` If a
  replaced item stays on this drive, it adds `Replacing moves the old items to the Trash on this
  drive, so they still take up space.` The answers are **Cancel** (default), **Open Trash**, and
  **Copy Anyway** / **Move Anyway**. It warns and never refuses.
- `volume_name`: "your main drive" for the home folder's filesystem, otherwise GIO's mount name,
  otherwise the mount folder's name.

**A full drive during a copy:** `Report::no_space` (new) is set from the error's kind
(`ErrorKind::StorageFull` in P2bn's copy loop), never from its text. The summary reads `The drive
is full: “<name>” was only partly written, so it's incomplete (N of M items done)`.
- *Differs from the brief:* the summary gives items, not bytes (the report has no byte count),
  and there's no Open Trash button on the summary.

**Delete on a trash folder:**
- `trash_location(path, data_home, uid)` recognises `<data>/Trash` and anything under it, and
  `…/.Trash-<uid>` and `…/.Trash/<uid>` anywhere, by whole path components (P2bm's staging
  folder `Trash/.gimbal-part` is inside the home trash).
- `file.trash` checks every selected path before planning:
  - from the window, it shows **"This is the trash on “<volume>”"** (or "inside the trash"), with
    the body from the brief, **Cancel** and **Open Trash**;
  - from the agent or CLI it's a refusal.
  - Log: `refused trash of a trash location <path>`.
  - With a mixed selection nothing is trashed, and the "inside" wording is used.

**Closing during a job** (`fm-ui/src/app.rs`, `fileops/dialogs.rs`):
- Closing the last window (after the preview's own question) or Quit, while a job runs or waits,
  asks **"A <job> is still running"**.
- The body gives how much is done and how many jobs wait, and says what Keep Running and Stop
  and Close do.
- The answers are **Keep Running** (default, P2bn), **Stop and Close** and **Cancel**:
  - Stop and Close cancels every job and waits for the worker (5 s at most, logged), then closes
    or quits.
  - Keep Running is described in P2bn.md.
- Closing a window that isn't the last doesn't ask.
- `quit_now` logs `job N interrupted at shutdown: done/total bytes; partial target <path>` when a
  job is still running.

## Tests

- `space::tests`:
  - `needed_bytes_follow_the_answers` (skip, keep both, replace on another drive and on the
    main drive, a same-device move, a refused item);
  - `trash_folders_are_recognised_by_whole_components` (the brief's near misses).
- `fileops::tests::the_trash_margin_is_a_gib_or_one_percent` (P2bm).
- fm-ui `dialogs::tests`:
  - `the_space_question_says_why_and_what_replace_does`;
  - `a_trash_folder_explains_itself`;
  - `the_close_question_names_the_job`.
- `scripts/check.sh` passes; see P2bn.md for the counts.

## Live checks (Claude, Dec 9) [observed]

These ran in a scratch copy of the app (release build) on a private Broadway display with a
private session bus and scratch XDG folders, as P2bm's.
- Copying a 10 TiB sparse file to the scratch destination showed **"Not enough space on “tmp”"**:
  "This copy needs about 11.0 TB; 773.8 GB is free." Cancel wrote nothing. ("tmp" is right: the
  scratch destination is on its own part of the disk. Kyle's second drive shows its own name.)
- Delete on `.Trash-1000` on the tmpfs "drive" showed **"This is the trash on “shm”"**; Cancel
  left it.
- The close question appeared while a delete of an 8 GiB file ran ("A move to the Trash is still
  running").

## Not done (say if wanted)

- No Open Trash button on the full-drive summary, and no bytes in it.
- Free-space checks for extract and compress (their size isn't known in advance; the brief left
  them out).

## Released

Dec 9 in Gimbal Files 0.2.2 with P2bn (see P2bn.md's Released).
