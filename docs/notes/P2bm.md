# P2bm: one Trash, on the main drive

Brief: `../gimbal-files-prompts/phase2/P2bm-one-trash.md` (Kyle, Dec 9, 2026). Built by Claude
on Kyle's word ("implement the one trash prompt as well before we release a 0.39.1"), on top of
main at 5374367. **P2bl isn't built yet**, so the parts of P2bm that change P2bl (section 6: the
Replace sentence and the two-drive space count) aren't here. P2bl's own brief still describes
per-drive trashes for a Replace; when P2bl is built, its Replace on another drive now puts the old
target in the main drive's Trash. Its brief needs that sentence changed before handing off.

## What changed

**Delete goes to one Trash.** [read] `fileops/home_trash.rs` decides the route for every trash
in fm-core (`trash_path`, `trash_and_record`, a Replace's old target, an undo that trashes):
- **GIO's `trash()`**, as before, only when the item is on the same filesystem as both the home
  folder and the home trash (`$XDG_DATA_HOME/Trash`). GLib's `glocalfile.c` compares an item with
  `$HOME`'s device and only renames into the home trash. An administrator tab and GVfs network
  folders (`$XDG_RUNTIME_DIR/gvfs`) also stay with GIO.
- **Otherwise Gimbal's own route** (`trash_to_home`), following the Trash Specification 1.0's
  home trash:
  1. make `Trash/{files,info}`, mode 0700;
  2. reserve a name (`name`, then `name.2`, `name.3`…) by creating `info/<name>.trashinfo` with
     `O_EXCL`, holding an absolute, percent-encoded `Path=` (`trashinfo::format` /
     `percent_encode`, new) and a local `DeletionDate=`;
  3. `rename`, and on `EXDEV` copy with `copy_tree` (now cancellable) and the job's progress;
  4. remove the original with the checked removal.

  On a failure or cancel before the original is removed, Gimbal's partial copy and its
  `.trashinfo` are removed, and the original is untouched. If the copy doesn't match, the copy is
  removed and the original kept. If the removal stops part way, the complete copy stays in the
  Trash, and the error says part of the original couldn't be removed.
- **[observed] This also fixes Delete in `~/.cache` on Gimbal OS**, where GIO refused ("Trashing
  on system internal mounts is not supported"). `~/.cache` is its own btrfs subvolume (`st_dev`
  58, `~` 56). The two fm-core tests that failed on Kyle's desktop for this reason pass now.
- A top folder of a drive (a mount root) is refused: "it's the top folder of a drive".

**The checked removal** (`remove_after_copy`): every entry of the source must be in the copy with
the same kind. Regular files must have the same size, and symlinks the same target. Only then is
the source removed bottom-up (`fs::remove_dir_all`, which never follows a link). It's used by:
- the cross-drive trash;
- a move between drives: Kyle, Dec 9, the originals are removed, no longer trashed. An
  administrator source keeps trashing through GVfs;
- a restore or undo that copies a trash entry back to another drive.

**No room on the main drive.** `plan_trash` adds up the items that would be copied and compares
the total with the home trash's filesystem (`filesystem::free`, `filesystem::size`). The margin
is the larger of 1 GiB and 1% (`trash_fits`). Short: those steps get `Conflict::NoRoomInTrash`
and the plan carries `TrashRoom { needed, free, paths }`. When the free figure is unknown, there's
no check. Log: `trash: room check: N item(s) from other drives need X bytes, Y free on the main
drive[, short]`.
- **The window** (only a job with no agent authorization) asks:
  - **"Not enough room in the Trash"**: `Deleting “<name>” copies it to the Trash on your main
    drive. It needs about <size>; <free> is free there.` (for several items: "Deleting these
    copies them… They need…"). The answers are **Cancel** (default) and **Delete Permanently**.
  - Then **"Delete “<name>” permanently?"** (or "these N items"): `This can't be undone.`, with
    **Cancel** (default) and **Delete**.
  - After both answers, the trash job is cancelled ("Nothing was moved to the trash"). A
    `DeletePermanent` job (Scope::User) runs for the items that didn't fit, and a new trash job
    for any others. Log: `permanent delete (no room in the Trash) after job N: …`.
- **Agent and CLI jobs** run on: the items are refused with "there isn't room for it in the Trash
  on the main drive".
- `DeletePermanent` with Scope::User now removes a folder as a tree (`remove_tree`). Before, it
  used GIO's `delete`, which fails on a non-empty folder. It's still not a catalogue command:
  `command/tests.rs` keeps exactly `trash.empty` and `trash.delete-permanently`. The UI builds
  the request only after its own confirmation (an administrator tab, or the two no-room
  questions). Cancel stops between items; a folder that's being removed finishes.

**Restore across drives.**
- `TrashBackend::local_path` (new, defaulting to `None`): `GioTrash` reads
  `standard::target-uri`, which GVfs gives for top-level trash items (`trash.rs`'s fingerprint
  notes).
- When that path's device differs from the original location's, the Trash page's restore copies
  it back (`restore_files` → `copy_back`), checks it, and removes the entry and its
  `.trashinfo`. GVfs's own restore is a move with `NO_FALLBACK_FOR_MOVE`, which fails across
  drives. Undo of a trash does the same.
- A failed or cancelled copy back removes its partial copy, and the item stays in the Trash.

**Progress.** A trash job that copies shows bytes: `plan_bytes_total` counts the items that go by
copy.

**The module comment's rule** is now: nothing deletes a user's file except Empty Trash and the
Trash page's Delete, Delete Permanently after the UI's confirmation, and the checked removal after
a copy.

## Tests

- `home_trash::tests`: the route (same filesystem, another drive, `~/.cache`'s case, a trash on
  another filesystem, admin, network, unknown); `name`, `name.2`, `name.3`; the checked removal
  (an identical tree is removed; bytes, a missing entry, a kind change and a link change each
  remove nothing); a link is removed, never its target.
- `fileops::tests`:
  - `.trashinfo` round trip with spaces, `%`, UTF-8 and a non-UTF-8 byte;
  - the margin;
  - `one_trash_across_drives_in_a_scratch_home`: a child with `XDG_DATA_HOME` under
    `/tmp/gimbal-p2bm-*` (btrfs) and items under `/dev/shm/gimbal-p2bm-*` (tmpfs). It checks:
    Delete of a folder tree (absolute `Path=`, bytes total); undo; `name`/`name.2`; the Trash
    page's restore through a backend's `local_path`; a cancel; a cross-drive move with nothing
    trashed; a 10 TiB sparse file refused with `NoRoomInTrash` and `TrashRoom`; and a
    `DeletePermanent` of a folder tree. Kyle's real Trash is compared before and after.
- `tests/trash.rs`:
  - `a_cross_filesystem_folder_move_removes_its_source_after_a_checked_copy` (was "…trashes its
    source"), now with its undo;
  - `an_unremovable_source_keeps_both_copies` (was "untrashable": GIO's refusal no longer
    applies). A read-only source folder: the copy is made, the removal fails, and both stay.
- fm-ui: `the_no_room_question_names_the_sizes`.
- **[observed] `scripts/check.sh` passes**: fmt, clippy, 1,388 tests on a private Broadway display
  (fm-core 684 + 6 + 11, fm-ui 635, others 52), the release build and `cargo deny`. The build
  shell on Gimbal OS needs `poppler-utils` for the PDF tests and `gtk4.out` for
  `gtk4-broadwayd`.

## Live checks (Claude, Dec 9) [observed]

These ran on the release build in a scratch copy of the app: a private Broadway display
(`:47`, viewed in the built-in browser), a private `dbus-daemon` (started with the scratch XDG
dirs, so the gvfsd-trash it started used the scratch trash), scratch `XDG_*` folders under
`/tmp/gimbal-p2bm-live` (btrfs), and the "other drive" `/dev/shm/gimbal-p2bm-live` (tmpfs).
Everything it started was stopped by PID afterwards. Kyle's real Trash is untouched (0 entries
before and after).

1. **Delete of a folder on the other drive**: "Moved 1 item to the trash". The folder left
   tmpfs. `Trash/files/Photos 2025` held both files, and `info/Photos 2025.trashinfo` held
   `Path=/dev/shm/gimbal-p2bm-live/Photos%202025`. The progress line read 3000006/3000006 bytes.
2. **The Trash page** listed it with its original location. **Restore** copied it back (both
   files, same sizes), and the Trash was empty: "Restored 1 item".
3. **No room**: Delete on a 10 TiB sparse file showed "Not enough room in the Trash"
   ("It needs about 11.0 TB; 872.8 GB is free there."). **Cancel** left the file, with "Nothing
   was moved to the trash". Delete again → **Delete Permanently** → "Delete “huge.img”
   permanently? This can't be undone." → **Delete**: "Permanently deleted 1 item", and the file
   was gone.
4. **A 1 GiB file** from the other drive: progress 468 MB → 941 MB → 1073741824 bytes, then
   "Moved 1 item to the trash".

**Found and fixed during the live checks:** the second question first opened from the first
one's response, and the first version read the answer in `closed`. AdwAlertDialog's `choose`
emitted `closed` before `response`, so the answer read as Cancel. The answer is now read on the
next main-loop turn after `closed`, and the second question opens then.

On Broadway a newly opened dialog ignores a click until the pointer moves; that happened with
the first dialog too. It's Broadway, not the app.

**Not run live:** cancelling a copy to the Trash part way (a 1 GiB tmpfs → btrfs copy takes
under a second), and a move between drives through the window (the path bar can't be typed into
through Broadway in the browser). Both are covered by `child_one_trash` and `tests/trash.rs`. A
real second drive (Kyle's Nvme-Storage-1) and USB sticks are for Kyle's hands: Delete there should
now land in the main Trash.

## Outside these files

- `../gimbal-files-prompts/phase2/P2bl-full-drive-and-stopped-copies.md`: its Replace sentence
  and decision 3 (a replaced target counts as freeing nothing) are out of date on another drive.
  P2bm's section 6 says what to change.

## Released

Dec 9 as Gimbal Files 0.2.1 (`cd53b05`, tag `v0.2.1`; Kyle: "Release both"),
in gimbal-nix main=stable=`4c22e59` with Gimbal Manager 0.39.1. The flake
build is `/nix/store/b9fqdhml…-gimbal-files-0.2.1`. `scripts/release.sh`
(the signed tarball and `.deb` for the README's install steps) is Kyle's to
run. The README already says 0.2.1, so those steps point at files that
don't exist until he runs it.
