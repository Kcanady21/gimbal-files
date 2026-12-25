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
- Finished copies wait until there are 256, or until the next item is begun and either a second has
  passed or that item is big: 64 MiB, or about a thousand files. Then: one flush, one journal write that
  says `Removing`, and only then are the originals compared and removed. The item being copied is never
  interrupted for them, so they can wait as long as one item below that size takes: a few seconds on a
  slow stick. (Until round 1 this said "at most 1 second", which wasn't so: a finished copy waited for
  the whole next item, whatever its size.)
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
- **[observed]** Each fix's tests fail on `924e607`, in a scratch copy: 24 of the 26 in
  `tests/review_dec24.rs`, and the tests inside modules one by one. The other two pass there and guard
  what already worked: `files_with_any_name_can_be_copied_moved_renamed_and_deleted` and
  `a_cancel_among_many_items_leaves_each_moved_or_untouched`. For 9, whose test needs a seam that isn't there, the
  review's probe did it (an `LD_PRELOAD` library that makes `link` fail).
- **[observed]** 18 runs of a job of 600 small files killed at a random moment (copy, move and delete,
  while copying and while removing), then resumed: nothing lost, and no original gone that the journal
  on disk didn't say was being removed. (These runs looked for hidden files only in the Trash. The check
  found one left after a copy or a move now and then: round 1, 2.)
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

## Round 1 of the check (Dec 24, evening)

The reviewing session found that all 19 hold, and five smaller problems
(`../gimbal-files-prompts/review-dec24/REVIEW-DEC24-fixes-r1.md`). Kyle: "Fix them first". One local
commit each, **not pushed, not released**.

| # | Commit | Was | Now |
| --- | --- | --- | --- |
| r1 1 | `cfed34b` | Clean Up took a finished copy that was waiting for its group for half-done, and removed its empty folders: a copied git repository no longer opened | An empty folder goes only when its original isn't empty, a hidden name only when the original has no such file. The group is settled before a big item, so "N of M items finished" is right |
| r1 2 | `47f153a` | A job killed between giving a file its final name and removing the hidden one left both for good | The hidden name goes whenever the resume finds the file under its final name |
| r1 3 | `e23e6df` | A key that did nothing replaced "1 failed" for good, with its details | The other message has its four seconds, then the failure line is back |
| r1 4 | `36100aa` | Stop and Close threw away the partial copy of the file it was on | It stays with its note when 8 MiB or more were written, and the resume continues it |
| r1 5 | `aa03bcf` | After a quit that was called off, every later cancel kept its journal | Only the job that was running is kept. The next one that starts takes the mark back |

### Checked

- **[observed]** `scripts/check.sh` three times in a row on `aa03bcf`: "all checks passed", 1,549 tests,
  `headless.sh: private Broadway`, no `gtk4-broadwayd` left.
- **[observed]** Each new test fails on `eb8d88e`, in a scratch copy. The test that kills jobs part way
  counts hidden files after a copy and a move too: 14 of 24 runs failed on `eb8d88e`, none of 24 now
  (four at a time).
- **[observed]** The check's own probes: `p1_`, `p2_` and `p3_` (the small file's original is gone after
  43 ms instead of after the whole job), `q1_`, `q2_` with the call the window makes now, and
  `r1_killed_jobs.rs`: 36 jobs killed, then cleaned up or killed again and resumed, with nothing lost,
  broken or hidden, and no journal or Trash name left.
- **[observed]** Live, the release build in the private setup:
  - **3:** "Copied 0 of 1: 1 failed", then Delete with nothing selected and a paste that couldn't be
    read: each said why, and the failure line came back both times.
  - **4:** Quit and Stop and Close 5.9 GB into a 19 GB file. The next launch's Resume logged "continuing
    … from 5905580032 bytes", and the file is identical.
  - **1:** the app killed during a big file after a git repository: "1 of 2 items finished". Clean Up
    with the repository's record set back to `copying`: all its folders stay, git opens it, and the
    partial file is gone.
- Not tried live: Cancel in the unsaved-changes question (5). Its test runs the window's own Stop and
  Close and then cancels a second job.

### Decided along the way

- **1:** Clean Up doesn't compare file contents. It only ever removes hidden names and empty folders, so
  asking of each empty folder whether its original is empty is enough to leave a whole copy alone.
- **2:** the hidden name goes too when the finished file and its original no longer match: the file is
  reported as before, and the hidden one is of no use to anybody.
- **3:** it's in the status line itself, not only for a refused key and a paste, so no message can wipe a
  failure line any more. While the other message shows, a click still opens the failure's details.
- **4:** the same for a delete from another drive, whose copy is made in `Trash/.gimbal-part`: that copy
  and its reserved name stay when the app is closing. Before, its item started over.
- **5:** window tests still never write journals, except this one, which names a scratch folder
  (`GIMBAL_TEST_JOBS`, read only in test builds).

### Found, not fixed

- **[observed]** Two items with one name in one move between drives, the second answered Replace: the
  first one's copy is trashed while it still waits for its group, so the first is reported as "the
  original didn't match the copy, so both are kept". Nothing is lost (its original stays, and its copy is
  in the Trash), but before the groups (11) it was simply moved. **Fixed in round 2.**
- **[read]** `folder/view.rs` writes "too large to drag" into the status line by itself, past the rule
  of 3.
- **[read]** A folder that holds both `a.txt` and somebody's own `.a.txt.gimbal-part`: copying `a.txt`
  may remove the copy of the other. A move then keeps the originals.

## Round 2 of the check (Dec 25)

Kyle, about the first bullet just above: "Let's fix the small thing too". Its cause turned out to be
wrong in every Undo of such a job, on one drive as well and in 0.5.1. **Not pushed, not released.**

| # | Was | Now |
| --- | --- | --- |
| r2 1 | Two items with one name in one job, the second answered Replace. Between drives, the first was compared with the item that had replaced it: "both are kept" | The first is finished before the Replace trashes it (`Batch::settle_before_replacing`), in a resumed job too |
| r2 1 | Undo took what the Replace had trashed for something that was there before the job. After a move, the first item's old place got the second one's contents, the first stayed in the target folder, and the second "couldn't be moved". After a copy, an Extract or a restore, the first stayed behind | Undo knows what the job had put there itself (`RecordBuilder::replace`): a moved item goes back to where it came from. A copy, or an item restored from the Trash, is in the Trash already, where an undo puts it |
| r2 2 | Cancel while a file was on its way between another drive and the Trash, for a Replace, a restore or an undo, said "1 failed … cancelled". Stop and Close at that moment lost the job it said "can be resumed next time" (4 and r1 4, not finished there) | Cancelled, everything is where it was, and the job is offered again. The functions that go to and from the Trash say whether Cancel stopped them (`CopyStop`) instead of only why |
Nothing was lost before either: what a Replace takes away is in the Trash.

### Checked

- **[observed]** `scripts/check.sh`: "all checks passed", 1,556 tests, `headless.sh: private Broadway`, no
  `gtk4-broadwayd` left. Each new test fails without its fix, in a scratch copy.
- **[observed]** 48 jobs (move and copy; one drive, another drive, and between the two; files and folders;
  two and three with one name, with and without one there before): 48 of 48 done and undone right. On
  `bf8d214` 42 were done right and none was undone right; on `924e607` 48 and none.
- **[observed]** About 3,000 random jobs (2 to 9 items, three names, files and folders from two drives, random
  answers) against a small model of what should be where: every one right, nothing lost, every Undo back to
  the exact state before. On `bf8d214` about three of four were wrong.
- **[observed]** 252 jobs of 36 items, 12 names from 3 folders, killed part way (a third of them again during
  the resume): every resume finished with every file where it belongs, and none lost.
- **[observed]** The second item can't be read, or Cancel stops it, or the first is saved again before it's
  replaced, or something new is at an old place when Undo runs: what can go back goes back, each by itself.
- **[observed]** 2,000 files that each replace one: the same time as before, to within a second.
- **[observed]** Live, the release build in the private setup: two `report.txt` cut from two folders and pasted,
  Replace, "Moved 2 items", Ctrl+Z, both back with their own contents. On one drive and between two.
- **[observed]** Live: Replace of a 20 GB file on another drive, Quit and Stop and Close while it went to the
  Trash. Both files stayed, no part was left, and the next launch's Resume finished it.
### Found, not fixed

- **[observed]** The question for two picked items with one name says "already exists in the target folder",
  though nothing is there yet. Replace then puts the first of the two in the Trash, which it doesn't say. **Fixed in
  round 3.**
- **[observed]** While a Replace takes a big file on another drive to the Trash, that file counts as done but
  not in the total: Quit said "10.3 GB of 13 bytes is done". **Fixed in round 3.**
- **[observed]** Killed (or a power cut) at that same moment, the part that was copied stays hidden in
  `Trash/.gimbal-part`, with its unused name in `Trash/info`. The resume does the Replace again, and nothing is
  lost, but nothing removes them either. 0.5.1 does the same. **Fixed in round 3.**
- **[observed]** Killed while the journal is being written, its temporary file stays in the jobs folder. 0.5.1
  does the same. **Fixed in round 3.**

## Round 3 of the check (Dec 25)

Kyle, about the list just above: "Fix all three first". **Not pushed, not released.**

| # | Was | Now |
| --- | --- | --- |
| r3 1 | Two picked items with one name: the question said one "already exists in the target folder", with nothing there, and not that Replace puts the other picked one in the Trash | "More than one “report.txt”. Another item you're moving has this name too. Replace keeps the one from “two” and puts the other in the Trash." It follows the answers before it: with one there already, the first question is about that one, and only after a Replace is the second about the first item. The plan knows it (`Conflict::AnotherItem`), so a dry run says "another item of this job has the same name" |
| r3 2 | "10.3 GB of 13 bytes is done" | What a Replace takes to the Trash from another drive is part of its item's size (`Sizer`), in a resumed job too, and a skipped item isn't counted. Finished copies don't wait for such a Replace any more either (r1 1) |
| r3 3 | Killed while a Replace took a big file to the Trash, the part that was copied stayed hidden in `Trash/.gimbal-part` | The next start clears it (`FileOperations::clear_leftovers`, before the worker's first job), whatever was taking it there, and the temporary file of a journal that was being written |

### What a start may clear (r3 3)

No original is removed before its copy has left `Trash/.gimbal-part`. So a piece of a file there is of no use,
and neither is a copy whose original is still the same. A whole file that is nowhere else, or a folder whose
original is gone, goes into the Trash instead. Left alone: what a job's record names (Resume and Clean Up see to
that), a copy whose drive isn't there to look, and a name with nothing copied for it, which may be another
program's. A Gimbal Files that copies there holds a lock on the folder until it ends, and nothing is cleared
while another one has it.

### Checked

- **[observed]** `scripts/check.sh`: "all checks passed", 1,564 tests, `headless.sh: private Broadway`, no
  `gtk4-broadwayd` left. Each commit passes by itself. Broken on purpose, each new test fails.
- **[observed]** The probes of round 2 again: 48 of 48 jobs and undos right, 308 random jobs right, and 90 killed
  jobs resumed with nothing lost and no hidden copy or temporary file left.
- **[observed]** Live, the release build in the private setup: both questions and the one that follows a Replace,
  then Undo with all three files back. "2.9 GB of 21.5 GB is done" while a 20 GB file went to the Trash. Killed
  there with 4 GB copied, the next start cleared it, and the same Replace then ran to 21,474,836,493 of
  21,474,836,493 bytes.

### Found, not fixed

- **[observed]** Killed in the moment between reserving a name in the Trash and copying the first byte, the unused
  `.trashinfo` stays (about 100 bytes, shown nowhere). It can't be told from another program's.
- **[observed]** Killed while an undo or a restore copies something back to another drive: its hidden partial copy
  stays in that folder, since only copies, moves and deletes keep a journal. The item is whole in the Trash, and
  putting it back again uses the same hidden name, so that one goes then.
