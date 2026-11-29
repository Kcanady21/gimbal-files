# P2be — archives A4: Compress…

Written 2026-11-29 against the shared checkout, after A1 (`P2ay`) and A2 (`P2bd`).
No git command was run and the app was not launched; Kyle's instance was assumed to be running.
No new crate and no `Cargo.lock` change.

## What was built

### The request

`fm_core::fileops::Request::Compress { paths, name, kind, scope }`
(`crates/fm-core/src/fileops/mod.rs`):

- `paths` is the selection, `name` is the finished file name (with exactly one
  archive extension), and `kind` is `ArchiveKind::Zip`, `SevenZ`, `TarGz` or
  `TarXz`.
- The destination is the selection's shared parent joined with `name`, which is
  what `paths` already are. There is no separate destination argument, so a
  command can never write an archive somewhere the selection is not.
- `scope` is the source tab's access scope, like Rename, New Folder and New
  File. `with_scopes` updates it, so an administrator tab reaches planning as
  `Scope::Admin` rather than silently becoming `Scope::User`.
- `summary()` says `compress 3 item(s) into photos.zip`. `scope()` and
  `target_scope()` report the request's one scope.
- `request_for` maps `file.compress` to it, defaulting a missing `format` to
  ZIP.

### Planning

`plan_compress` is read-only and refuses the whole request with a `problem`
before any step can run:

| Situation | Answer |
|---|---|
| `Scope::Admin` | “Compress isn't available in an administrator tab.” |
| a kind A1 cannot create | `Gimbal can't create TAR archives.` (the catalogue never offers those) |
| no paths | “Nothing was selected to compress.” |
| paths in different folders | “Compress needs every selected item in one folder.” |
| a name that is not one legal component | `Conflict::InvalidName` |
| a missing parent | `Conflict::MissingDestination` |
| a missing source | `Conflict::MissingSource` |
| an existing destination (including a dangling symlink) | `Conflict::NameTaken` |

There is exactly one `Step`, `Action::Compress`, with the destination as its
target and the shared parent as its source. `NameTaken` is deliberately not
`TargetExists`: there is no menu answer that could overwrite an archive, so a
conflict is refused. The command's dialog normally makes the name free; the
plan is the guard for the CLI, the agent socket and a race.

### Execution

`FileOperations::execute` handles the step before the ordinary copy/move code:

- A planned conflict is turned into `ItemOutcome::Refused(conflict.text())`
  without touching the filesystem. This is what keeps a hand-built request with
  `name = "/etc/evil"` from ever reaching `std::fs`.
- Otherwise it calls A1's `archive::create(kind, paths, parent, dest,
  CreateOptions { level: Default }, cancel, progress)` on the fileops worker.
- A1's `Progress` (entries and bytes) is mapped to fileops' `Progress`; the
  `Reporter` therefore drives the existing row and bar with real bytes.
- The cancel closure is `cancellable.is_cancelled()`, so the row's Cancel
  reaches A1's own checks inside the zip/tar/7z writers and its `collect`
  walk.
- Success is one `ItemResult` with `Action::Compress`, the archive as target,
  and `Done`. A1's `CreateReport::skipped` sources become one extra result each
  with the new `ItemOutcome::SkippedWith(reason)` so the summary counts them as
  skipped and the details dialog can still show A1's sentence.
- An `ArchiveError` maps to `Failed(error.to_string())`; `Cancelled` marks the
  report cancelled and leaves no archive (A1's temp file is removed before it
  returns).
- No second job system was added: the request goes through `FileOps::submit`,
  the queue, `ProgressView`, Cancel, the status summary and the undo stack.

### Undo

A successful compress records `RecordKind::Compress { archive, size, modified }`.
`size` and `modified` are read from the archive immediately after the write.
Undo plans one `Action::Trash` step for it, never a permanent delete:

- missing archive → `Conflict::MissingSource`;
- a different size or modification time → `Conflict::Changed`;
- an administrator target scope → `Conflict::NoAdminTrash` (defensive; a
  compress can never be recorded from an administrator tab).

The check uses `fs::symlink_metadata`, so a replacement symlink at the same
name is also “changed”. This is the same size-and-mtime rule the brief asked
for. The archive then goes through the existing trash path and appears in the
undo stack like a copied file.

## The command and its name rules

`file.compress` (`crates/fm-core/src/command/catalogue.rs`) sits after
`file.move`:

- `Effect::Files`, `undo: true`, arguments `paths` (from the selection), a
  required `name`, and an optional `format` choice
  (`zip`, `7z`, `tar.gz`, `tar.xz`) defaulting to `zip`.
- The required `name` makes it unbindable, so it is not in `hotkeys.rs`'s
  `NAMES`; the P2as equality test still passes unchanged.
- `request_for` accepts it for the UI, hotkeys, CLI and agent through the same
  registry. The agent's busy check includes `FileRequest::Compress`, and
  `fm_agent::protect::check_request` checks each source and the destination
  like `file.copy`.

`compress_file_name` implements the name rules:

- an invalid component (empty, `/`, NUL, `.`, `..`, over 255 bytes) is left
  untouched so planning refuses it with the ordinary name error;
- a name already ending in the chosen format's extension is unchanged
  (`a.zip` stays `a.zip`, `photos.tar.gz` stays `photos.tar.gz`);
- a name ending in another archive extension has that extension **replaced**,
  not doubled: `photos.tar` + tar.gz → `photos.tar.gz`, `photos.zip` + 7z →
  `photos.7z`, `a.tar.bz2` + zip → `a.zip`;
- anything else gets the extension: `photos` → `photos.zip`.

This is the “say how you handle it” decision: replacing is the only rule that
cannot produce `photos.tar.tar.gz`, and it is what the form does when the user
switches formats.

## The form

The item menu entry is **Compress…**, placed directly after **Move To…** and
before **Move to Trash**. It is omitted in administrator tabs and on the Trash
page (Trash has its own menu, and the function also takes an explicit
`in_trash` flag so a test can prove it). The archive scope's own menu is
untouched; Compress is not in it.

`dialogs::open_compress` is a new popover in the rename/new-folder menu style
rather than an extension of `open_name_form`: the format row, the live
collision note and the extension rewrite would have made `open_name_form` a
four-way form. It has:

- a name entry, prefilled with `free_archive_name(parent, stem, Zip)` so the
  first suggestion never collides (`photos (2).zip` when needed). The part
  before the extension is selected, as Rename does.
- The default stem: one file → its `file_stem` (`report.pdf` → `report`); one
  folder → its whole name (`photos/` → `photos`); several items → the shared
  parent's name, or `Archive` at `/` or when the parent has no name.
- a **Format** `gtk::MenuButton` (“ZIP” initially) whose popover lists ZIP,
  7z, tar.gz and tar.xz as the same `gl-menu-item` rows the rest of the menus
  use. Choosing one rewrites the entry's extension, reselects the stem and
  re-checks the collision.
- an inline dim note when the finished name exists (“photos.zip already
  exists”); the Compress button is insensitive until the name is free. An empty
  or invalid name gets its own short note and the same sensitivity rule.
- **Compress** and **Cancel**. Enter activates Compress when it is sensitive;
  Escape closes the popover (GTK's own close). The dialog calls
  `begin_dialog`/`end_dialog` and `set_editing`, so hotkeys and editing keys
  stay out of the grid while it is open.
- `Caller::Ui` dispatch of `file.compress` with every `paths` value plus
  `name` and `format`.

ZIP is chosen on every open; the format is not remembered. Remembering it
would be a one-setting follow-up (a `[fileops] compress_format` key), but Kyle
decided against a setting for now.

After a successful job, `FileOps` takes the archive from the report and, only
if the job's window still shows the archive's parent folder, calls the model's
`selection_all` for that name and scrolls it into view. If the user navigated
away, nothing is selected or scrolled. The archive is not auto-entered; A2's
Enter behavior is unchanged.

## Progress, cancel and summary

- `OpKind::Compress` adds the verb “Compressing”. The existing row says
  “Compressing 3 of 120” with the byte-driven bar A1 reports, and the existing
  Cancel button cancels the run.
- A real mid-run cancel is tested with a 16 MiB pseudo-random file and a
  `gio::Cancellable` cancelled from another thread: the report is cancelled,
  the archive is absent, and no `.gimbal-part-*` temp file remains.
- The status line says “Compressed 12 items into photos.zip” and appends the
  ordinary `: 1 skipped, 1 failed` tail. `failure_lines` includes skipped
  sources with A1's reason, so the existing Details button shows them. The
  count of “items” is the selection count from the request; the archive name
  is the Done result's target.

## What was reused, and safety

- Reused: the fileops worker and queue, `Reporter`/`Progress`, `ProgressView`,
  the Cancel button, `Report`/summary/Details, the undo stack and trash
  backend, the status line, `free_archive_name`, A1's four writers, and the
  existing `item_menu_in_scope` shape.
- **Symlinks:** A1's `collect` uses `fs::symlink_metadata` for every source and
  entry. A selected symlink is stored as a link (zip stores the target bytes;
  tar stores the link type) and is never opened or traversed. A symlink inside
  a selected folder is treated the same way. 7z cannot store links, so A1 puts
  them in `CreateReport::skipped` with “7z archives cannot store symbolic
  links”. `resolve_source` canonicalises the **parent** only, so a source
  reached through a symlinked folder is resolved and must still be under the
  base; the final component stays a link. Special files are skipped, not
  opened.
- A second Compress while the first runs is an ordinary queued fileops job; its
  plan runs after the first and sees the new file as `NameTaken` (or a free
  `(2)` name if the dialog chose one). The form checks the name before submit;
  A1's `create` checks `dest` again and hard-links without replacing.
- Everything runs on the fileops worker; the GTK thread only builds the form
  and paints progress.

## Tests

New fm-core tests (`crates/fm-core/src/fileops/tests.rs`):

- `compress_names_add_or_replace_one_archive_extension` — every double
  extension case, invalid names, uppercase and spaces;
- `compress_default_names_follow_one_item_or_the_parent` — one file, one
  folder, several files, `/`, a dotted folder and `archive.tar.gz`;
- `compress_planning_refuses_mixed_parents_admin_and_a_taken_name` — admin,
  mixed parents, name taken, missing source and invalid name;
- `compress_writes_archives_that_a1_lists_back` — a zip and a tar.gz whose
  `a.txt` and `sub/b.txt` entries round-trip through A1's `list`;
- `a_conflicted_compress_plan_never_writes_through_the_conflict` — a taken
  destination is refused and its bytes are untouched;
- `a_cancelled_compress_leaves_no_archive_or_temp_file` — a real cancel;
- `compress_undo_is_refused_after_the_archive_changed` — the stored identity;
- `compress_undo_trashes_the_archive_in_a_scratch_trash` — a parent test that
  re-runs `child_compress_undo` (ignored) with `XDG_DATA_HOME` under
  `~/.cache/gimbal-tests/…`; it checks the archive is in that scratch Trash and
  that Kyle's real Trash is unchanged.

New fm-core command tests: `compress_is_a_files_command_defaulting_to_zip_and_has_no_hotkey`
in `catalogue.rs`, plus `file.compress` in the reviewed catalogue order in
`command/tests.rs`.

New fm-ui tests: the Compress… placement and its absence in an administrator
tab and in Trash (`fileops/menu.rs`), and the Compress summary/details with a
skipped source (`fileops/progress.rs`).

The route tests were extended for `file.compress` in Trash and inside an
archive, so neither can reach the hidden real selection.

### Gates [observed]

From `$PROJ` with the 1.95.0 toolchain (`PATH="$T:$PATH"`),
`scripts/check.sh` printed `all checks passed`:

- `cargo fmt --all --check` — clean;
- `cargo clippy --workspace --all-targets -- -D warnings` — clean;
- `cargo test --workspace` — **1289 passed, 0 failed, 35 ignored**:
  fm-agent 23 + 16 socket, fm-cli 13, fm-core 620 + 6 + 11
  (2 + 6 + 11 ignored), fm-ui 600 (16 ignored). One of fm-core's two ignored
  tests is this brief's `child_compress_undo`; the other is pre-existing.
  `scripts/check.sh` still passes with them ignored.
- `cargo build --workspace --release` — finished;
- `cargo deny check` — `advisories ok, bans ok, licenses ok, sources ok`.

The full workspace run was repeated after the final conflict guard and the
note counts above are from it. No test left a file under `/tmp` or
`~/.cache/gimbal-tests`; the trash test removes its own harness folder.

## API citations

- `gtk4-0.11.5:src/auto/menu_button.rs:294` — `MenuButton::set_popover`;
  `:275` — `set_label`.
- `gtk4-0.11.5:src/auto/editable.rs:221` — `Editable::select_region`.
- `gtk4-0.11.5:src/auto/popover.rs:425` — `Popover::popdown`.
- A1: `crates/fm-core/src/archive/create.rs:89` — `create`; `:165` —
  `free_archive_name`; `:209` — `collect` (the `symlink_metadata` walk).
- `crates/fm-core/src/fileops/mod.rs` — `Request::Compress`,
  `plan_compress`, `compress_file_name`, `default_compress_stem`,
  `RecordKind::Compress` and the execute branch.
- `crates/fm-ui/src/fileops/dialogs.rs` — `open_compress` and
  `dispatch_compress`.
- The reveal path: `WindowUi::reveal_name` → `Content::reveal_name` →
  `FolderView::reveal_name`/`SplitView::reveal_name` →
  `FolderView::scroll_to_item`.

## Changes outside the brief's output list

The new `Request` variant is exhaustive in two places outside the listed
files, and the reveal needs a view method:

- `crates/fm-agent/src/protect.rs` — `check_request` now checks a Compress's
  sources and destination like Copy.
- `crates/fm-ui/src/agent/mod.rs` — the busy-queue check includes
  `FileRequest::Compress`, so an agent gets the same “too many jobs” answer.
- `crates/fm-ui/src/app.rs` — one argument: the item menu gets
  `ui.trash_active()` so Compress… is omitted on the Trash page.
- `crates/fm-ui/src/frame.rs`, `content.rs`, `split.rs`, `folder/view.rs` —
  a small `reveal_name` chain, because `Content`'s folder view is private and
  `scroll_to_item` was private. This is what “select it and scroll it into
  view” needs; the selection itself uses the existing `selection_all`.
- `crates/fm-ui/src/trash.rs`, `folder/archive.rs` — route entries refusing
  `file.compress` on those pages (and the matching route assertions).
- `crates/fm-core/src/command/tests.rs` — the reviewed catalogue order test.

All are small and listed here rather than silently changing behaviour.

## What still needs a live session (Claude's script)

Kyle's instance was not launched. The six checks:

1. Right-click one folder → Compress…: the name is the folder's, ZIP is
   selected, the existing row appears on a large folder, and the new `.zip`
   is selected and scrolled into view. `unzip -l` (or entering it once A2 is
   in) shows the contents.
2. Select several files → Compress…: the name is the parent folder's. Switch
   through 7z, tar.gz and tar.xz: the extension follows each time. Make one of
   each and list them.
3. Type a name that exists: the note appears and Compress is insensitive.
4. Compress a large folder and press Cancel half-way: no partial archive and
   no `.gimbal-part-*` temp file remain.
5. Ctrl+Z after a compress: the archive moves to the Trash.
6. In an administrator tab and on the Trash page, Compress… is not offered.

Worth watching in the live run: the nested format `MenuButton` popover inside
the form popover (it is the one non-standard control), and the scroll after a
job that finishes while the window is in a split tile.

## Claude's review (Nov 29)

**Verdict: approved with two small fixes, pending Kyle's live run.**

Gates [observed]: `scripts/check.sh` with 1.95.0 passes before and after the fixes,
**1289 passed, 0 failed, 35 ignored** (the agent's count matches).

Read against the brief:
- The request, plan, execute and undo are as asked. Planning refuses admin scope, mixed
  parents, a taken name (dangling symlink included), an invalid name and missing sources,
  and an execute with a planned conflict never reaches `std::fs`. Undo plans a Trash step
  and refuses on a size or mtime change. [read]
- `compress_file_name` replaces another archive extension rather than doubling it; the
  longest compound suffixes are matched first. [read]
- Menu placement after Move To…, absent in admin tabs and on the Trash page; A2's archive
  route and Trash route both refuse `file.compress`. A2's menus are untouched. [read]
- Files outside the Output list (fm-agent `protect.rs`, the UI agent busy check, the
  `trash_active()` argument in `app.rs`, the `reveal_name` chain, the two route tables) are
  each required by the new variant or by "select and scroll", and are listed in the notes.
  Accepted. [read]

Fixes:
1. **Scroll to the new archive raced the folder monitor.** The job finishes before the
   `GtkDirectoryList` lists the hard-linked file, so `reveal_name` usually returned false and
   only logged. Selection is by name in the model and lands once listed
   (`FolderView::apply_selection` on settle), but the scroll ran once.
   `reveal_created_archive` now retries the scroll every 100 ms for up to 2 s, stopping if
   the window leaves that folder. [read]
2. **Compressing an archive suggested `a.tar.zip`.** `default_compress_stem` now strips a
   whole archive extension from a single file (`a.tar.gz` → `a`, `Photos.ZIP` → `Photos`);
   the test was updated. [observed: test passes]

Live run: `/tmp/gimbal-p2be/run.sh`. Its work folder is `~/.cache/gimbal-tests/p2be-live`
with `XDG_DATA_HOME` inside it, so Ctrl+Z trashes into a scratch Trash (GIO can't trash on
`/tmp`). The script removes that folder at the end.
