# Fixes from the Dec 24 review

Kyle, Dec 24: "Fix All 19 in a subchat on high effort", after a review of the Gimbal Files code at
`924e607` (0.5.1 plus the removal of `spike/`). Built by Claude in local commits on `main`. **Not
pushed, not released.** The brief is `../gimbal-files-prompts/review-dec24/REVIEW-DEC24-fixes.md`.

## What was wrong, and what it does now

### Could lose, misplace or expose files

| # | Commit | Was | Now |
| --- | --- | --- | --- |
| 1 | `90c1081` | Paste read 64 KiB of the clipboard: 1,000 cut files pasted as 661 | It reads to the end (at most 64 MiB, refused past that). A paste that does nothing says why in the window |
| 2 | `289acaa` | Replace trashed `Project` while `Project/Project` was being moved out of it | The question stays, without Replace, and says why. "Apply to all" refuses that one item. A linked path to the same folder isn't a conflict. The source is checked before anything is trashed |
| 3 | `27fd284` | After the check, a move between drives removed the whole folder, with files saved meanwhile | Only what was compared goes, and only while it's still the same file. What stays is named |
| 4 | `545eb42`, `d3fcbc6` | Cancel was ignored during a move between drives | It stops within one 8 MiB piece and keeps every original. What arrived is in Undo. "Cancelled", not "1 failed" |
| 5 | `b2c62a7` | A copied `700` folder became `755` with today's date | Each copied folder gets its original's mode and time after its contents |
| 6 | `f9f532a` | One pipe among 100 files stopped the copy at the fifth | The rest is copied, and what was left out is named. A move or delete then removes no original |
| 7 | `d766d53` | Resume merged a waiting item into the folder in its way | The answers are in the journal and carried out. No known answer: both are left alone |

### Didn't work, or was slow

| # | Commit | Was | Now |
| --- | --- | --- | --- |
| 8 | `e40962c` | Everything refused in a folder opened through a link | Links are followed for the folder something goes into, never for the item |
| 9 | `f5dfa04` | Extract and Compress failed without hard links (FAT, exFAT) | `fsutil::place` is shared by copies, Extract and Compress |
| 10 | `fbd6601` | A name like `Caf\x82.txt` blocked every command, silently | Old zip names are read as code page 437. The window carries paths as paths. A refused menu entry or key says why |
| 11 | `c642888` | 20 to 27 ms per file picked by itself | One flush and one journal write per group (`fileops/batch.rs`) |
| 12 | `cffed2b` | Copies on btrfs took time and space; sparse files filled up | The kernel copies each piece, and holes are skipped |

### Smaller

| # | Commit | Now |
| --- | --- | --- |
| 13 | `480c304` | A folder can't go into itself through a link |
| 14 | `d6f99de` | The administrator helper reaches everything from the open item, never through a link |
| 15 | `1b29bd2` | The agent's protected paths are resolved in the kernel's order |
| 16 | `bb9924d` | The last of two entries with one name is listed and extracted |
| 17 | `e2e05c7` | Hard-linked files in a tar are extracted |
| 18 | `a70be1a` | The sidebar says "NVME 3", not `NVME\x203` |
| 19 | `70d1bde` | `Project v1.2 (copy)`, `a (copy).tar.gz`, and long names fit in 255 bytes |

## How the promises of P2bn hold with grouped writes (11)

- A target is `Copying` in the journal on disk before anything is written there. One write covers the
  next 256 items, and only those whose target was free and has no question to it.
- Finished copies wait at most 1 second or 256 items. Then: one flush, one journal write that says
  `Removing`, and only then are the originals compared and removed.
- A record can be a little behind. Resume compares a copy that still says `Copying` with its original,
  and an item whose source is gone and whose target is there is done.
- A move or delete that is only a rename writes no journal, so if the app is killed in the middle of
  one there is nothing to resume: each file is in one place or the other.

## Before and after (11 and 12)

**[observed]** Kyle's NVMe (btrfs), the review's own probes, debug builds, journal on:

| | `924e607` | Now |
| --- | --- | --- |
| 500 files copied one by one | 17.0 s | 0.11 to 0.13 s |
| 500 files moved on one drive | 13.6 s | 0.01 s |
| 1,000 files deleted | 23.4 s | 0.10 s |
| 2,000 files deleted (no journal) | 25.1 s | 0.18 to 0.21 s |
| 2 GiB file copied on one drive | 0.90 s, 2 GiB of space | 13 to 20 ms, none (`btrfs filesystem du`: all shared) |
| 3 GiB sparse file | 1.2 s, 3 GiB on disk | 0.06 s, 0 on disk |

The administrator helper on 100,000 files, release builds (14): Make Mine 0.19 s before and 0.13 to
0.18 s now, copy 2.1 s and 2.0 s, delete 1.5 to 1.6 s and 1.7 s.

## Checked

- **[observed]** `scripts/check.sh` in the skill's build shell: "all checks passed", 1,544 tests
  (1,498 before), `headless.sh: private Broadway`, no `gtk4-broadwayd` left.
- **[observed]** Each fix's tests fail on `924e607`, in a scratch copy: `tests/review_dec24.rs` whole,
  and the tests inside modules one by one. For 9, whose test needs a seam that isn't there, the
  review's probe did it (an `LD_PRELOAD` library that makes `link` fail).
- **[observed]** 18 runs of a job of 600 small files killed at a random moment (copy, move and delete,
  while copying and while removing), then resumed: nothing lost, and no original gone that the journal
  on disk didn't say was being removed.
- **[observed]** A 2 MB drive (a tmpfs in a private namespace): a copy and a move of 8 MB stop at once,
  every original stays, and what arrived is in Undo.
- **[observed]** Live, the release build in the brief's private setup (own home, bus and headless
  Mango, real key presses):
  - **1:** 1,000 files cut and pasted: all 1,000 arrived, in 0.07 s.
  - **2:** `Project/Project` pasted beside `Project`: the question has Skip, Keep Both and Cancel, and
    the sentence. Skip changed nothing.
  - **4:** a 12 GB move, Stop and Close: stopped in 17 ms, the app closed, all 12 originals there. The
    next launch offered it, and Resume finished it with identical files.
  - **8:** New Folder and a paste of 1,000 files in a linked folder.
  - **10:** Delete, undo, cut and paste of `Caf\x82.txt` together with an ordinary file. Delete with
    nothing selected says "Nothing is selected".
  - **11:** 1,000 files copied in 0.4 s and deleted in 0.13 s.
  - **18:** the sidebar shows "NVME 3".

## Decided along the way

- **2:** the same rule covers every item of the job, not only the one with the question, and an archive
  extracted beside the folder it's in.
- **4:** Stop and Close says "it can be resumed next time", but a cancel removes the journal. For a
  copy that was never true; for a move it was true only because the cancel was ignored. A job stopped by
  closing now keeps its journal (`journal::keep_stopped_jobs`). Jobs still waiting are dropped, as before.
- **8:** a restore from the Trash follows the link too.
- **10:** a folder whose name isn't UTF-8 can't be pinned (config.toml is text), and says so.
- **11:** an item with a Replace or Keep Both answer still gets its own journal write (about 8 ms).
- **15:** `missing/../x` is refused now: the kernel can't follow it either.
- **16:** the rule is in the shared index, so it holds for a zip with a name twice as well.
- **17:** a hard link to something that isn't a file in the tar is still left out.

## The new direct dependency

`rustix` 1.1.6, pinned, with only `std` and `fs`. It was in `Cargo.lock` already, so nothing new is
downloaded. fm-core has no `unsafe`, and the standard library has no safe call for these: `seek` with
`SeekFrom::Data` and `Hole` (12, `rustix-1.1.6:src/fs/seek_from.rs:44`), and `openat2` with
`ResolveFlags::NO_SYMLINKS` (14, `rustix-1.1.6:src/fs/openat2.rs:14`), `unlinkat`, `chownat`, `mkdirat`,
`symlinkat` and `readlinkat` (`src/fs/at.rs`). `cargo deny check` passes.

## Not checked

- A real USB stick with FAT or exFAT (9), a real power cut, and the helper as root (14): its jobs ran as
  Kyle's user. Kyle's hand check after a release: Delete, Make Mine and Copy as Administrator once each.
- The Cancel button in the progress row wasn't pressed by itself: the keyboard didn't reach it in the
  private setup, which has no pointer. It calls the same `cancel_current` as Stop and Close.
- Extract and Compress in a linked folder, and 9, 13 to 17 and 19, only in tests.

## Found, not fixed

- **[observed]** After many small files are copied into the folder on screen, its listing can stand
  still for about 2 seconds, so Ctrl+A right then selects nothing. It's the GTK stall `folder/view.rs`
  recovers from; the short-lived `.gimbal-part` names set it off.
- **[read]** Undo of a delete from another drive still flushes once per item.
- **[read]** When part of an original couldn't be removed after a move between drives, the move isn't
  in Undo (as before).
- **[read]** Undo of a copy from an administrator location to the user's own folder trashes the copy
  through `admin://`, which has no trash.
- **[read]** GNU sparse files in a tar are still left out as special files.
