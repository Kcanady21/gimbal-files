# P2bf — archives A3: getting things out

Written 2026-11-29 against the shared checkout, after A1 (`P2ay`), A2 (`P2bd`) and A4
(`P2be`). No git command was run, the app was not launched, and no new crate was added
[observed: no git/app commands in this session].

## What was built

`file.extract` is a fileops job (queue, progress, Cancel, conflicts, summary, Details and
undo), not a second job system. It is reachable as **Extract Here** / **Extract To…** on a
real archive file and on rows inside an archive, and as **Extract All To…** in an archive's
empty-space menu. Copying rows inside an archive also becomes this job, both through
`file.copy` and through the private clipboard/drag type.

### The request

`fm_core::fileops::Request::Extract { archive, entries, to, wrap, scope }`
(`fileops/mod.rs:86-99`) [read]. `entries` are inner archive paths, empty meaning the whole
archive. `wrap` is filled by planning, never by a caller. An administrator destination is
refused in planning with the brief's sentence.

Two more `Request` shapes support the job:

- `Request::OpenArchiveEntry { archive, entry, app, chooser, scope }`, a private,
  menu-less request for the read-only cache copy behind Open / Open With. It is not in the
  catalogue and no command can build it. I used the existing fileops worker rather than a
  second worker because it already gives the ordinary progress row, the Cancel button, the
  queue and the terminal report; a private worker would have had to duplicate all four.
- `Request::Extract` itself is also built from `file.copy`.

**Where a copy becomes an extract.** `classify_copy_sources` (`fileops/mod.rs:316-365`)
splits each source with A1's `split_path`: a non-empty inner path is an archive entry, an
empty one is a real file (including an archive file being copied as a file). One archive's
entries become `Request::Extract`; two archives or a mix return the one sentence
"Copy from one archive at a time". `request_for` uses it for `file.copy` and
`file.extract`; the UI's paste and every Gimbal drop target use it too. `request_for` is
the place because every caller (UI, hotkey, CLI and agent) already passes through it, so
no path that names an entry can fall through to `Request::Copy` with sources that do not
exist [read].

**Several archives.** The UI splits `file.extract` with more than one archive into one
queued job per archive, in selection order (`app.rs:run_file_command`). `Request` names one
archive, and the agent protocol reserves one job per command, so `request_for` refuses a
multi-archive extract from the CLI/agent with "Extract one archive at a time from this
caller." That is a deliberate limit, not a silent first-only choice [inferred from the
single-job protocol; see `fm-ui/src/agent/mod.rs`].

### Planning and the smart rule

`plan_extract` (`fileops/mod.rs:2756`) does every read on the worker:

- missing archive, `NotAnArchive`, or an index error gives A1's `Display` sentence;
- an administrator destination, a destination that is a through-path (or under the
  archive's own path), and a missing/non-folder destination are refused before any step;
- every requested inner path must exist in the index, otherwise A1's `NotFound` sentence.

The rule is exactly the brief's:

| Archive root | Result |
|---|---|
| one item | no wrap; that item lands directly in `to` |
| several items | one step, a new folder named after the archive without its whole extension (`a.tar.gz` → `a`), through `free_folder_name` |
| no items | no steps, "Nothing to do" |

`archive_stem` uses the same compound-extension list as `default_compress_stem`, so
`photos.zip` and `photos.tar.gz` both give `photos`. `free_folder_name` is the new small
helper beside A1's `free_archive_name`; it gives `a`, `a (2)`, … and counts a dangling
symlink as taken. A taken name therefore never reaches the conflict menu.

A whole archive with several roots is **one** step (the wrap folder), as the brief says.
One step per top-level item is used when there is no wrap and for copied entries. A
step's target is `to/name`; an existing target is `Conflict::TargetExists`, so the existing
fm-ui conflict flow asks Replace / Skip / Keep Both / apply-to-all exactly as for a copy. A
wrap folder is free at plan time and is never a conflict.

### Execute, conflicts, cancel and undo

`execute`'s `Action::Extract` branch (`fileops/mod.rs:1900`) reuses Copy's code:

- **Skip** writes nothing;
- **KeepBoth** uses the existing `free_copy_name` (so `a (copy).txt`, `a (copy 2).txt`);
- **Replace** calls the same `trash_and_record` Copy uses before extracting. It trashes,
  never deletes permanently.

The step fixes the top-level name itself (free `(copy)` name, or the trashed-and-replaced
original), and A1 is then called with `ConflictPolicy::Skip` so a file that appears in a
race is skipped rather than overwritten. A1's own `KeepBoth` cannot rename a top-level
folder (it would leave the existing folder and rename files inside it), which is why the
step chooses the `to/name` first and `extract_one` rewrites the entry's root to it.

A whole archive with a wrap calls A1's `extract` once. Every other step calls the new
`archive::extract_one` (`archive/extract.rs:134`), which writes one selected entry (and its
folder tree) so it lands at exactly `to/name`. This helper was necessary: A1's `extract`
preserves the whole inner path, so a copy of `docs/report.txt` would have landed at
`to/docs/report.txt` instead of `to/report.txt`. It reuses A1's index, safety checks,
budget, temp-and-rename writes, folder times and progress; only the root path is rewritten.

A1's `Progress` (entries and bytes) drives the existing row and bar. Cancel is
`cancellable.is_cancelled()` inside A1's own checks, so entries finished before the cancel
stay and A1's temp-and-rename means no half-written file remains. This matches Copy.

The report has one `ItemResult` per step (`Action::Extract`, "extract"/"extracted"), plus
one result for each nested entry A1 skipped (symlink, special file, already exists) or
refused (encrypted, unsafe, unsupported) with A1's own sentence. The summary's
"skipped/refused/failed" tail and the Details dialog therefore show the reason.

**Undo reuses `RecordKind::Copy`**: `copies` are the created top-level targets and
`replaced` are the targets Replace trashed. Undo plans Trash steps for the copies and
Restore steps for the victims, exactly as undoing a copy does. Copy's undo has no
size/mtime check on a copied item: a created item changed after the job is still trashed
by undo, while a missing item is refused. That is the same behaviour here [read:
`plan_undo`, `RecordKind::Copy`]. Nothing ever uses a permanent delete.

### Commands and routes

`file.extract` (`catalogue.rs:458`) is `Effect::Files`, `undo: true`, with required `paths`
and optional `to`. A required `paths` keeps it off the hotkey list (the P2as NAMES test is
unchanged) [observed]. Without `to` it is Extract Here (each archive's own folder), with
`to` it is Extract To…. `fm-agent`'s `protect.rs:128` checks the archive as a source and
the destination like `file.copy`; `OpenArchiveEntry` checks the archive source.

`folder/archive.rs`'s route changed:

| Command | Before | After |
|---|---|---|
| `file.copy`, `file.copy-to-clipboard` | Refuse "later update" | Allow (private clipboard / Extract) |
| `file.open-with` | Refuse | Allow (read-only cache copy) |
| `file.set-default-app`, `file.open-as-admin` | Refuse "later update" | Refuse "Not available inside an archive." |
| writes, `file.compress`, `file.paste`, `file.cut` | Refuse read-only | unchanged |
| `file.properties`, `search.open` | Refuse later | unchanged |

### Menus

- **A real archive file** (`is_archive_file`, so a `.rar` or a file with archive bytes
  missing is not one): **Extract Here** then **Extract To…**, as a pair, immediately after
  the Open / Open With / Open as Administrator group and before Open in New Group
  (`menu.rs:item_menu_for`). They are absent in administrator tabs, on the Trash page and
  in the file chooser. The chooser flag is a new `item_menu_for` argument; the old
  `item_menu_in_scope` is a test-only wrapper. Several selected archives get both entries;
  a mixed selection gets neither.
- **`archive_item_menu`**: folder → Open, Copy, Extract To…; file → Open, Open With…,
  Copy, Extract To…. Properties stays out.
- **`archive_background_menu`**: **Extract All To…** (the whole archive, smart rule) is the
  first item after the New Tab / New Window group and directly above Refresh.
- `choose_folder` already used by Copy To… now opens on the archive's real folder for
  Extract To… and for Copy To… on a row inside an archive.

### Opening a file inside an archive

Double-click/Enter, Open or Open With on a file row dispatches `file.open` /
`file.open-with`; the app detects a through-path and submits `OpenArchiveEntry`. Planning
lists the index on the worker and refuses a folder, an encrypted, unsafe or unsupported
entry with A1's sentence. Execution writes `read_entry` into
`$XDG_CACHE_HOME/gimbal-files/archive-open/<id>/<name>`, one unique `<id>` per open
(pid + nanos + counter), then sets `0444`. The window shows "Opened a read-only copy of
<name>" on the status line and launches it with the same `launch_file` path as a real file,
or with the chosen app / the Open With submenu.

The ordinary progress row appears and its Cancel works; a cancelled or failed open removes
its `<id>` folder, so no copy is left. A nested archive is just a file entry, so it opens
with its default app; A3 does not enter it.

**Cache sweep.** `clean_archive_open_cache` (`fileops/mod.rs:3729`) removes direct children
of `archive-open/` older than 24 hours. It canonicalises the root and every candidate and
only removes a candidate whose canonical parent is exactly the canonical root; symlinks are
not directories and are skipped. A test proves an old direct child is removed, a recent one
and a symlink's outside target are kept. The worker sweeps after every open; the UI sweeps
once per process off the GTK thread (skipped under `cfg(test)` so tests never touch the
user's real cache).

### Copy, paste and drag

- **Clipboard.** `file.copy-to-clipboard` inside an archive writes
  `application/x-gimbal-archive-entries`, one through-path URI per line, and nothing else
  (`clipboard.rs:31`, `:200`). A Gimbal paste reads that type first, classifies the paths
  and submits `Request::Extract`; another app finds no `text/uri-list`, GNOME or KDE
  format to paste.
- **Drag.** The two archive drag sources offer `archive_content_for`, a union of a custom
  boxed `GimbalArchiveEntries` value (so another Gimbal window reads it locally) and the
  same text as the private MIME type, with the source actions reduced to COPY. There is no
  `gdk::FileList`. Every `dnd.rs` target now accepts both `FileList` and
  `GimbalArchiveEntries`; `paths_from_value` reads either. `drop_on_folder` classifies the
  paths and runs an Extract; `drop_on_trash` refuses archive entries.
- **CLAUDE.md's "add no MIME types by hand"** is about real files, where a `FileList`
  lets GTK add `text/uri-list` and the portal types
  (`gtk-4.22.4:gdk/gdkcontentserializer.c:1045-1050`). Archive entries are not real files;
  offering a `FileList` would hand out paths that do not exist. The private type is the
  point, and the outgoing drag has no file-list representation.
- Dropping archive entries on the same archive's tab, or another archive, is refused with
  A2's read-only sentence before any job. Dropping a real file on an archive tab is still
  refused.

### Progress, summary and reveal

`OpKind::Extract` says "Extracting N of M" with A1's byte bar and the existing Cancel.
`OpKind::Open` says "Opening". Summaries: "Extracted 12 items to Downloads",
"Extracted photos.zip to photos" for a wrapped Extract Here, and "Opened a read-only copy
of report.pdf". A1's skipped/refused entries add the usual tail and Details.

After a job, `reveal_created` (generalised from A4's `reveal_created_archive`) selects
every top-level target and scrolls to the first listed one, retrying every 100 ms for 2 s
while the window still shows `to`. A4's monitor race is unchanged.

## What was reused

The fileops worker, queue and `Reporter`/`Progress`; the Cancel button; the plan/decide/
execute split; fm-ui's conflict flow; the summary/Details functions; the trash backend and
`trash_and_record` for Replace; `free_copy_name` for Keep Both; `RecordKind::Copy` for
undo; A1's `list`, `extract`, `read_entry`, limits and safety checks; A4's reveal retry;
the existing folder chooser; `folder::archive`'s cache and `FileInfo` rows; A2's route
shape. No second executor and no new dependency.

## Tests

New fm-core tests in `fileops/tests.rs`:

- `file_extract_and_copy_sources_build_the_requests_the_brief_names` — extract with and
  without `to`, a row extract, copy from one archive, two archives and a mix;
- `the_smart_rule_wraps_only_when_the_archive_has_several_roots` — one root file, one
  root folder, several roots, a taken wrap name;
- `extract_planning_refuses_admin_inside_archives_and_bad_archives`;
- `extract_here_and_extract_to_write_the_contents_a1_lists`;
- `copying_two_entries_out_uses_their_own_names_not_the_archive_path`;
- `extract_skip_and_keep_both_answer_a_top_level_item_conflict`;
- `an_extract_cancel_leaves_finished_entries_and_no_temp_files` — a real cancel from
  another thread, complete landed files, no `.gimbal-extract-*` temp, and an undo plan
  naming the partially written wrap folder;
- `an_encrypted_entry_is_refused_with_a1s_sentence`;
- `a_hostile_archive_is_refused_and_writes_nothing_outside` — a zip-slip entry plus a good
  one, the refusal sentence and the outside path absent;
- `extract_replace_and_undo_use_a_scratch_trash` (parent) and `child_extract_replace_and_undo`
  (ignored, re-run in a child with `XDG_DATA_HOME` under `~/.cache/gimbal-tests/…`):
  Replace trashes the victim, undo restores it and trashes the extracted copy, a wrapped
  folder's undo removes the folder through the trash, and the real Trash is unchanged;
- `the_archive_open_cache_sweep_is_old_direct_children_only` — old direct child removed,
  recent child and symlink target kept.

New fm-ui tests: the Extract Here/To pair and its placement, absence in admin/Trash/portal
and in a mixed selection; the archive row menu for a file and a folder; Extract All To… in
the archive background menu; the private clipboard format/parse and `formats_have_files`;
the route table; and a real-GTK assertion that `archive_content_for` advertises the private
MIME type and not `text/uri-list`. New fm-core command tests: `file.extract` is Files,
undoable, optional `to`, and not bindable; the catalogue order test includes it.

### Gates [observed]

From `$PROJ` with the 1.95.0 toolchain (`PATH="$T:$PATH"`), `scripts/check.sh` printed
`all checks passed`:

- `cargo fmt --all --check` — clean;
- `cargo clippy --workspace --all-targets -- -D warnings` — clean;
- `cargo test --workspace` — **1303 passed, 0 failed, 36 ignored**: fm-agent 23 + 16
  socket, fm-cli 13, fm-core 632 + 6 + 11 (3 + 6 + 11 ignored), fm-ui 602 (16 ignored).
  One ignored fm-core test is this brief's `child_extract_replace_and_undo`; one is A4's
  compress child; the rest are pre-existing.
- `cargo build --workspace --release` — finished;
- `cargo deny check` — `advisories ok, bans ok, licenses ok, sources ok`.

No test left a file under `/tmp` or `~/.cache/gimbal-tests`; the two trash children remove
their harness folders.

## API citations

- `gdk-4.22.4:gdk/gdkcontentformats.c:174-185` — `gdk_content_formats_new_for_gtype`
  contains the GType; `:808-826` — `gdk_content_formats_builder_add_gtype`;
  `gtk-4.22.4:gtk/gtkdroptarget.c:917-946` — a drop target's formats come from its GType;
  `:970-995` — `gtk_drop_target_set_gtypes`.
- `gtk-4.22.4:gtk/gtkdragsource.c:609` — the drag begins with the source's actions after
  `prepare`, so reducing the actions to COPY there is effective; a cell reused for a real
  file restores COPY | MOVE in the same place.
- `gtk4-0.11.5:src/drop_target.rs:12-20` — `DropTarget::set_types`;
  `gdk4-0.11.5:src/auto/content_provider.rs:28,40,50` — `for_bytes`, `for_value` and
  `new_union`.
- `glib-macros-0.22.9:src/lib.rs:819-840` — the `glib::Boxed` derive used for
  `GimbalArchiveEntries`.
- `gtk-4.22.4:gdk/gdkcontentserializer.c:1045-1050` — GTK serialises `GdkFileList` as
  `text/uri-list`, which is why a real-file drag may use a `FileList` and an archive drag
  may not.
- `fm-core`: `archive/extract.rs:103` (`extract`), `:134` (`extract_one`),
  `:215` (`extract_indexed`); `archive/create.rs:181` (`free_folder_name`);
  `fileops/mod.rs:316` (`classify_copy_sources`), `:2756` (`plan_extract`), `:2891`
  (`plan_open_archive_entry`), `:3729` (`clean_archive_open_cache`), `:3774`
  (`execute_open_archive_entry`).
- `fm-ui`: `fileops/menu.rs:120` (`item_menu_for`), `fileops/clipboard.rs:31` and `:200`,
  `dnd.rs:1016` (`archive_content_for`), `fileops/mod.rs:816` (`reveal_created`),
  `app.rs:2435` (`open_archive_entry`), `app.rs:5581` (`archive_opened`).

## Changes outside the brief's output list

- `crates/fm-core/src/archive/extract.rs`, `create.rs`, `mod.rs`: `extract_one`,
  `free_folder_name` and their exports. The brief allows a small archive helper.
- `crates/fm-core/src/command/tests.rs`: the reviewed catalogue order now includes
  `file.extract`.
- `crates/fm-ui/src/agent/mod.rs`: the busy-queue match includes the new request variants.
- `crates/fm-ui/src/folder/view.rs`: the two drag sources (the brief's "drag source only"),
  one real-GTK assertion for the private content type, and one message for a non-UTF-8
  entry that used to name the removed A2 constant (`open_position`).
- `crates/fm-ui/src/fileops/mod.rs`: the generalized reveal and the private open request's
  finished/launch hand-off.
No dependency, `Cargo.toml`, `Cargo.lock` or `deny.toml` change.

## What needs a live session (Claude's checks)

Kyle's instance was not launched. The ten checks in the brief all still need a live run,
especially:

1. `photos.zip` (one root folder) → Extract Here; `mixed.tar.gz` (several roots) →
   Extract Here, then again for `mixed (2)/`.
2. Extract To… on `sample.7z`, with the chooser opening on the archive's folder.
3. Two entries inside `sample.zip` → Ctrl+C → another folder → Ctrl+V; paste into a text
   editor pastes nothing.
4. Drag a folder out of `sample.zip` onto a tab pill and a sidebar place, then onto Firefox
   or a text editor: the drop is refused there.
5. Extract over existing files: Replace (old file in the Trash), Skip and Keep Both.
6. Double-click `README.txt` inside an archive: read-only copy, opening in the text editor,
   status says it is a copy; Open With… works.
7. Cancel a large extract half-way: finished files stay, no temp files, Ctrl+Z trashes
   them.
8. Ctrl+Z after Extract Here trashes the new folder.
9. An encrypted zip: entries refused with A1's sentence in Details.
10. Administrator tab, Trash page and file chooser: Extract Here/To… are not offered.

Worth watching in the live run: the custom drag payload on Wayland (the real-GTK test
proves its formats but only a real drag proves the compositor negotiation), the nested
folder Keep Both rename, and a job that finishes while the window is in a split tile.

## Claude's review (Nov 29)

**Verdict: approved with two fixes, pending Kyle's live run.**

Gates [observed]: `scripts/check.sh` with 1.95.0 passes before and after the fixes,
**1303 passed, 0 failed, 36 ignored** (the agent's count matches).

Read against the brief [read]:
- `Request::Extract` is a fileops job; planning (index read, smart rule, refusals) runs on the
  worker, and `finish_operation` now reports the plan's request so the filled-in wrap name
  reaches the summary.
- Conflicts reuse Copy's `free_copy_name` and `trash_and_record`; A1 is called with `Skip`
  after the step fixes the top-level name. `extract_one` was needed so a copied entry lands
  at `to/name`, not `to/<inner path>`, and it reuses A1's checks and temp-and-rename writes.
- Undo reuses `RecordKind::Copy`, and a cancel leaves only whole files. Both are tested with a
  real cancel and a scratch Trash.
- Drag and clipboard carry only the private type. Admin drops are refused before the archive
  branch, pin drops refuse archive entries, and Trash drops refuse them.
- The files outside the Output list (A1 helpers, `worker.rs`, agent busy check, view drag
  sources) are each needed and listed. Accepted.

Fixes:
1. **The cache sweep could leave Gimbal's cache.** It canonicalised the root, so if
   `archive-open` (or `gimbal-files`) were a symlink to a user folder, it would have removed
   that folder's subfolders older than a day. It now refuses when the root or its parent is a
   symlink, and only removes names `next_open_id` makes (`<pid>-<nanos>-<n>`). The test adds
   a foreign old folder (kept) and a symlinked root pointing at an old, id-shaped user folder
   (kept, 0 removed). [observed: test passes]
2. **Every copy walked each source's path.** `classify_copy_sources` called `split_path` (a
   stat per prefix) for every source, on the GTK thread for a paste or drop. A source that
   exists on disk is now classified as a real file after one stat; only missing paths are
   split. A through-path never exists, so the result is unchanged.

Noted, not changed:
- With several top-level steps (copying several entries, no wrap), the progress row's totals
  are per step, so the bar restarts for each item. Cosmetic.
- Pin drops of archive entries show the read-only sentence; "only folders can be pinned" would
  read better. Cosmetic.
- The file chooser's missing Extract entries are covered by the menu test only; the portal
  isn't enabled on Kyle's desktop.

Live run: `/tmp/gimbal-p2bf/run.sh` (seeds in `/tmp/gimbal-p2bf/seed`, including a 1 GB
`big.tar.xz` for the cancel). Work, Trash and cache are all under
`~/.cache/gimbal-tests/p2bf-live`, which the script removes at the end.

### Kyle's live run (Nov 29) and the fixes after it

From Kyle's report and `/tmp/gimbal-p2bf/out/run.log` [observed]:

1. **Open With never showed the app list.** For an archive row, `file.open-with` without an
   app went straight to the extract job with `chooser: true`; after the job,
   `archive_opened` anchored the submenu to the window itself, where a popover doesn't show.
   Now an archive row with no app falls through to the ordinary submenu: `content_types`
   already falls back to guessing from the name when the path can't be queried. Picking an
   app dispatches again with `app`, which extracts the copy and launches it. The `chooser`
   branch in `archive_opened` is now unused by the UI.
2. **Dragging `pics` out of `sample.zip` failed as a zip bomb.** `pics/large.txt` is 3,000
   bytes packed to a few dozen, past A1's 100× entry ratio. Small text routinely does that.
   `ArchiveLimits` gains `ratio_floor` (default 64 MiB): neither ratio applies below it, and a
   tiny archive may still unpack up to the floor, never past it. A1's bomb test now sets a
   1 MiB floor to match its 16 MiB stand-in bomb; a new test covers the 3 KB case.
3. **Every `tar -C dir .` archive reported "1 refused".** The `./` root entry normalised to
   nothing, which A1 marks unsafe. A folder entry made only of `.` components (not starting
   with `/`) is now the root itself and is dropped from the index (`path::names_the_root`,
   tested with a hand-built `./` tar).
4. **No progress on the 1 GB tar.xz.** The plan listed the archive (12 s in the log), then
   `extract_one` listed it again before any byte was written, so Kyle cancelled during the
   second read. `FileOperations` keeps the index its plan read (with the file's size and
   mtime) and the job uses it through the new `extract_from_index` /
   `extract_one_from_index` / `read_entry_from_index`. A changed archive is read again
   (tested). Planning itself still shows no bytes while a tar.xz is decoded: a tar has no
   table of contents. That's now one read, not two.
5. **Zen opened README.txt.** The log shows that drag was of `work/dest/README.txt`, the real
   file pasted in step 3, so Zen getting it is correct. The archive-row drag still needs a
   live check.
6. **The Trash page showed the real Trash.** Gimbal lists Trash through gvfsd-trash, which
   runs with the session's `XDG_DATA_HOME`, while trashing is done in-process into the scratch
   Trash. Nothing reached the real Trash (checked `~/.local/share/Trash/info`). The Trash-page
   menu check is read-only, so the re-check uses the real Trash page for it.
7. Details on `secret.zip` worked: clicking the summary is the Details view.

Not fixed: after the step-3 paste, "the new item(s) … were not listed in time to scroll to"
(2 s). The items were selected and showed; only the scroll missed. Cosmetic; watch it in the
re-check.

Gates after the fixes [observed]: **1307 passed, 0 failed, 36 ignored.**
Re-check: `/tmp/gimbal-p2bf/recheck.sh`.

### Claude's headless re-check (Nov 29)

Kyle's main Gimbal was running, so no second instance. A scratch harness linked to fm-core
ran the window's own requests on copies of the live-run seeds [observed]:
- `sample.zip/pics` → dest (the drag/paste request): extracted, `pics/large.txt` present;
- Extract Here on `mixed.tar.gz`: one "extracted" line, no refused `./`;
- open `README.txt` inside `sample.zip`: cache copy written with mode `444`;
- `big.tar.xz` (1 GB): planned in 9.6 s (the one index read), first bytes 0.2 s after,
  finished at 23.8 s with progress every second; with a cancel at 15 s: cancelled, no
  `.gimbal-extract-*` temp, an empty `big/` left (no whole file had landed yet).

The real-GTK archive view test now also checks the offered formats after GTK's serializers
(`union_serialize_mime_types`): only `application/x-gimbal-archive-entries`. Another app has
nothing to accept, which is the refused drop Kyle should see with Zen.

Still Kyle's (GUI): the Open With list on an archive row, the drop on Zen, and the Trash page
menu.
