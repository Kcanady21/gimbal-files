# P2bj — archives, searching inside an archive

Written 2026-11-30 against the shared checkout, after P2bi. No git command was run, the app was
not launched, and no pointer or keyboard input was injected.

## What was built

Ctrl+F and the header search button now work in an archive tab. The query runs on the same search
page, matcher, ranking, limits, batching and cancellation as a folder search, but over the archive
tab's `ArchiveIndex` instead of the filesystem. A folder search never opens an archive; its roots
are unchanged.

Inside an archive tab the results are archive rows: the location column is the inner folder
(`docs/2024`), the icon comes from the entry's content type, an entry without a recorded time
shows A2's dash, and A2's warning sentence is on the row's tooltip. Enter on a folder navigates
the tab into it; Enter on a file opens A3's read-only copy. Right-click opens A2's archive row
menu, and an archive result can be dragged out with the same private Gimbal type and P2bh export
as the archive view.

## The source and its `EntryMeta` mapping

`fm_core::search::ArchiveSearchSource` (`crates/fm-core/src/search/archive.rs`) implements
`SearchSource` over one archive and its index:

- `resolve_root` splits the through-path at the archive's own path. The archive root and any
  folder entry are accepted; a file is `NotADirectory` and any other prefix is `NotFound`.
- `read_dir` turns `ArchiveIndex::children(inner)` into through-paths, `archive + entry.path`.
  Unsafe root entries keep their stored path (`../evil`), so `lstat` finds them through the same
  exact-path lookup A2 uses (`entry_at`: `index.entry` then the unsafe root children).
- `lstat` maps an `Entry`:
  - `Folder`/`File`/`Symlink`/`Other` to `folder_size::EntryKind`;
  - `size` is the unpacked size, 0 for a folder;
  - `modified_sec`/`modified_nsec` come from `Entry::modified`, both 0 when absent;
  - `device` is one constant (`1`) for the whole archive, so the walker's stay-on-device rule
    holds;
  - `inode` is `ordinal + 1` for a real entry and a stable FNV-1a hash with the high bit set for
    a synthesised folder, so no two folders collide and the walker's loop protection holds;
  - `blocks` is `size.div_ceil(512)` and `nlink` is 1.
- The archive root itself is a directory with inode 0 and no size.
- `details` adds A2's warning (`unsafe_path`, `encrypted`, `unsupported`) and the real
  modification time (or `None`), so the page can draw archive rows without touching the disk.

An unsafe entry is matched by the last component of its raw stored path (the walker's name comes
from `Path::file_name`), and it carries A2's warning. Every synthesised folder behaves as a
folder.

`SearchSource::details` is a defaulted trait method (`MatchDetails::default()`), so the native
walker and every test source are unchanged. `SearchMatch` gained `archived` and `warning`, and
the walker fills `modified_sec` from the details only for an archive match.

## How the index is reached

The UI builds `search::ArchiveSearch` in `app.rs` when the focused tab's root splits as a
through-path (`archive::split_path`). It carries:

- the archive path;
- the `ArchiveKey` at submit (path, length, mtime) for the on-disk check;
- the UI cache's `Arc<ArchiveIndex>` from the exact `CacheKey` (path, length and mtime), when the
  cache has it. The preview's key-agnostic `latest` is deliberately not used: an index whose file
  has changed is stale and is listed again;
- the process password store's password for this archive, when the window unlocked it;
- an `Arc<Mutex<Option<PasswordProblem>>>` the lazy listing fills in.

`SearchService` gained a per-job source (`start` keeps the native default; `start_with_source`
takes an archive source), so two workers can run a folder search and an archive search without a
second pool.

When the cache has the index, no archive read happens: the worker gets the same `Arc` the grid
uses. When it does not, `ArchiveSearchSource::deferred` lists the archive on the search worker on
its first `resolve_root`/`read_dir`/`lstat`, with the unlocked password if there is one. The page
shows its ordinary "Searching…" state during that read. A 7z whose file names are encrypted can
make that first listing return `PasswordNeeded`/`WrongPassword`; the source records the problem,
the runtime returns it in the tick, and the window opens P2bi's prompt. Unlock remembers the
password and resubmits the same query; Cancel closes the search. A wrong password is forgotten
before the retry prompt.

The password still never enters a `Request`, `Plan`, `Report`, log line or the agent socket. It
is held only by the UI's `ArchiveSearch` and the source, both in process memory.

## The page in an archive tab

- `folder::archive::route` now allows `search.open`; `SEARCH_LATER` is gone.
- `HeaderView` no longer needs an archive flag: the search icon is always sensitive and has no
  disabled tooltip. The archive pill keeps its package marker.
- `search.open` chooses `submit_in_archive` when `archive_search_for(root)` finds an archive,
  and the old `submit` otherwise. `restart` and `resubmit` keep the session's archive context,
  so Refresh and a resubmitted query stay in the archive.
- The page's headings, counts, status and scope line are the existing ones. The location column
  is computed from the walked root (the through-path root), so a root search shows `docs/2024`
  and a search started inside `docs` shows `2024`, never the archive path again.
- Archive rows use `content_type_guess` from the name for the icon (`inode/directory` and
  `inode/symlink` for folders and links, as A2 does), the unpacked size, the archive time (or
  `—`), and the warning in the tooltip and accessible description. A `warn` class is set on the
  row; the look module has no search-row warn rule, so the visual dimming is the tooltip, not a
  colour change.

## Result activation and the menu

`search::result_route(archived, kind)` is the pure rule:

| Result | Route |
|---|---|
| a real path (any kind) | the existing `begin_activation` disk probe |
| an archive folder | navigate the tab into it (`nav_go_path`) |
| an archive file, link or special entry | A3's `open_archive_entry` (`OpenArchiveEntry`) |

The model/session/generation is revalidated with the same `activation_valid` check before either
archive route, so a stale or reordered row cannot open or navigate elsewhere. Navigating away
lets the existing `validate` close the page; a successful file open closes it explicitly.

The results menu is `search::result_menu`, which is exactly `archive_item_menu` from
`fileops/menu.rs`: Open, Open With (files), Copy, Extract To… and Properties. There is no Rename,
Trash or Move. Every action carries the result's own paths. The read-only results page still
refuses file actions in general; `Process::names_archive_results` is the one exception, and only
when the command carries explicit `paths` that split inside the focused archive. A hotkey or a
no-argument command still cannot reach the hidden folder selection. Open With reuses the existing
anchor hand-off; Extract To… reuses the folder chooser.

Dragging an archive result builds `ArchiveExport` from the process cache, exactly as the archive
view does: the private `GimbalArchiveEntries` value for Gimbal drops and the P2bh file formats for
other apps, with COPY only. A native result offers no drag, as before.

## Changes on disk

An archive session monitors the archive file itself (not the through-path) with `monitor_file`.
A monitor event submits an `ArchiveCheck` to the existing evidence pool; it compares
`ArchiveKey::for_path` with the key captured at submit, off the GTK thread. A different length or
mtime (or a missing archive) revokes the session and the page closes with
"Search closed — the archive changed on disk." That is the search page's existing missing-root
behaviour: it stops rather than keeping rows that no longer describe the archive. A native root
keeps its existing `RootCheck` and "Search unavailable — …" wording.

## What stays the same

- A folder search never opens an archive. `archive_search_for` only splits a root that is a
  through-path; a directory named like an archive is not one.
- Searching in an administrator tab, the Trash page or the file chooser is unchanged. The picker
  has no archive tabs, and the admin search refusal still runs first.
- The native result path, its worker probe, its preview and its "go there and select it"
  activation are unchanged.
- No dependency, `Cargo.toml`, `Cargo.lock` or `deny.toml` change.

## Tests

New fm-core tests (`crates/fm-core/src/search/tests.rs`):

- `the_archive_source_maps_folders_entries_and_their_metadata` — root and folder resolution, the
  file/prefix refusals, root children order, file and folder `EntryMeta`, one device and unique
  inodes across the root and its entries.
- `a_synthesised_folder_gets_its_own_inode_beside_a_real_entry`.
- `archive_results_equal_a_native_search_over_the_unpacked_tree` — exact, prefix, substring,
  fuzzy and two folder-name queries; compares the final ranked `(inner path, name, score)`
  tuples against `NativeSearchSource` over the same tree unpacked, plus the match counts.
- `archive_search_stops_at_its_limits_and_its_cancel` — entry limit, result limit, and an
  immediately cancelled walk.
- `an_encrypted_archive_entry_is_marked_with_a2s_warning` — the `enc.zip` fixture's encrypted
  entry matches with `archived` set and A2's sentence.

New fm-ui tests:

- `crates/fm-ui/src/search/tests.rs`:
  `archive_results_route_before_the_disk_probe` (the pure routing table) and
  `the_results_menu_is_exactly_the_archive_row_menu` (menu equality, labels, no Rename/Trash/
  Move).
- `crates/fm-ui/src/folder/archive.rs`: the route table now expects `search.open` allowed.
- `crates/fm-ui/src/app.rs`: `an_archive_that_changes_on_disk_stops_its_search` (a headless
  session whose archive is rewritten; the archive check revokes the page), and
  `real_archive_search_finds_a_nested_entry` (outer) with its ignored inner. The outer sets
  scratch `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_DATA_HOME` and `XDG_CACHE_HOME` and passes
  the scratch root. The inner builds an archive with A1's `create`, fills the process cache,
  opens the archive tab, asserts the header search icon is sensitive, submits `report`, and gets
  `("report.txt", "docs/2024")`.

### Gates [observed]

From `$PROJ` with the 1.95.0 toolchain (`PATH="$T:$PATH"`), `scripts/check.sh` printed
`all checks passed`:

- `cargo fmt --all --check` — clean;
- `cargo clippy --workspace --all-targets -- -D warnings` — clean;
- `cargo test --workspace` — **1365 passed, 0 failed, 42 ignored**: fm-agent 23 + 16 socket,
  fm-cli 13, fm-core 666 + 6 + 11 (3 + 6 + 11 ignored), fm-ui 630 (22 ignored). The extra
  ignored test is this brief's real-GTK inner test; the rest are pre-existing.
- `cargo build --workspace --release` — finished;
- `cargo deny check` — `advisories ok, bans ok, licenses ok, sources ok`.

No test left a file under `/tmp`: the fm-core archive tests and the real-GTK test remove their
scratch roots. The real-GTK outer removes the shared scratch through `SearchScratch`.

## API citations

- `fm-core`: `search/archive.rs` (`ArchiveSearchSource`); `search/mod.rs` `MatchDetails` and
  `SearchSource::details`; `archive::split_location`; `ArchiveIndex::children`/`entry`;
  `ArchiveKey::for_path`; `ArchiveError::password_problem`.
- `fm-ui`: `search/mod.rs` `ArchiveSearch`, `submit_in_archive`, `resume_with_password`,
  `ResultRoute`, `result_menu`; `search/view.rs` `wire_row_menu`/`wire_row_drag`;
  `app.rs` `archive_search_for`, `prompt_search_archive_password`, `names_archive_results`;
  `fileops/menu.rs::archive_item_menu`; `archive_export::ArchiveExport::new`;
  `dnd::prepare_drag`/`set_internal_drag`/`drag_icon`; `fileops/dialogs::show_menu`.
- `gio-0.22.10`: `content_type_guess` and `content_type_get_icon` for the archive row icon
  (`src/auto/functions.rs:158` for the latter, the same pair A2 uses in
  `folder/archive.rs:141`).
- `gtk4-0.11.5`: `DragSource` actions/`connect_prepare`, `GestureClick` with button 3. The row
  drag copies the archive view's COPY-only action rule.
- No `unsafe` block was added.

## What needs a live session

Kyle's main instance was not launched. The brief's checks still need Claude's live run:

1. Inside `sample.zip`, Ctrl+F, type `report`: `docs/2024/report.txt` appears with its folder in
   the location column. Enter opens it read-only.
2. Search `2024`: the folder appears. Activate it: the tab goes into `docs/2024`.
3. Inside `docs` (not the root), search `README`: nothing if it is outside the start folder.
4. A fuzzy query (`reprot`) finds `report.txt`, as in a folder search.
5. Right-click a result: the archive menu (Open, Open With, Copy, Extract To…, Properties), and
   each action works. Drag a result to another Gimbal window and to Zen.
6. `big.zip` (5,000 entries): search stays responsive.
7. In a `~/Downloads`-style folder search, a name inside `sample.zip` is not found.

Worth watching: dragging from a search row on Wayland (the real-GTK test proves the content, not
the compositor's negotiation), and the deferred-listing password prompt when a 7z with encrypted
names has been evicted from the four-entry cache.

## Changes outside the brief's output list

- `crates/fm-core/src/search/walk.rs` — fills the new `SearchMatch` fields.
- `crates/fm-core/src/search/tests.rs` and `crates/fm-ui/src/search/tests.rs` — the new tests.
- `crates/fm-ui/src/app.rs` — the result-menu entry point and refusal exception are part of
  result activation; one existing search test literal gained the two new `SearchMatch` fields.
- `crates/fm-ui/src/header.rs` — the old archive search-disabled test was renamed and narrowed to
  the pill marker; the search icon is now always sensitive.

No file outside the brief needed a change for behaviour. In particular, the warning is a tooltip
rather than A2's dimmed row: the search page has no warn rule and `look/css.rs` is outside the
brief.

## Notes and limits

- The walker derives a name from `Path::file_name`, so an unsafe entry stored as `../evil` is
  matched as `evil` and shown with A2's warning. Its through-path still carries the raw inner
  path, so `lstat` and the menu name it exactly.
- A deferred archive listing does not take the search job's cancel flag into `archive::list`; a
  cancel during a very large first listing is noticed when the list returns. The cached-index
  path starts the walk immediately, so this only affects an evicted cache.
- The results menu leaves the page open after Open on a file (the read-only copy opens and the
  status line says so). Enter on the same row closes the page. Both are the existing activation
  paths; no new command was added.

## Claude's review (Nov 30)

**Approved, with one small cleanup.** Gates [observed]: **1365 passed, 0 failed, 42 ignored**,
`cargo deny` ok, no scratch folders left under `/tmp`.

What I checked:
- **The source** (`search/archive.rs`). The root, folder, file and foreign-path rules, one
  device, ordinal inodes, and hashed inodes with the high bit for synthesised folders. A deferred
  listing records the password problem for the window and fails later calls with the same
  sentence. Unsafe entries keep their raw stored path, so `lstat` and the menus name them
  exactly. On disk such a path (`a.zip/../evil`) fails with ENOTDIR, because the archive is a
  file, so it can never reach a real file beside the archive.
- **Index reuse.** `archive_search_for` uses the exact `CacheKey`, never `latest`, so a changed
  archive is listed again. The `Arc` the grid holds is handed to the worker.
- **The refusal exception** (`names_archive_results`). It covers only `Caller::Ui` with an
  explicit, nonempty `paths` argument naming entries inside the focused archive, and only for
  Open, Open With, Copy, Extract and Properties. A hotkey or a command without arguments still
  can't reach the hidden folder selection.
- **Activation.** Archive hits are routed before `begin_activation` and after `activation_valid`.
  Native hits keep the probe unchanged. The preview pane already handles through-paths (A2's
  `show_archive_selection`), so selecting a result previews it the way A2's row does.
- **Rows.** Native rows get a `DragSource` that declines in `prepare` (no content provider), and
  `dnd::prepare_drag` only snapshots modifiers, so native rows behave as before.
- **The password path.** An `Unavailable` outcome only sets the page phase and keeps the
  session, so the tick's prompt and `resume_with_password` work. Wrong forgets the stored
  password before asking again.

Headless run [observed] (scratch harness over fm-core, on the P2bd seeds and P2bi's
`hidden-names.7z`):

| Check | Result |
|---|---|
| `report` at `sample.zip` root | `docs/2024/report.txt`, 1 row |
| `2024` | the `docs/2024` folder |
| `README` from `sample.zip/docs` | 0 rows (README.txt is at the root); from the root: 1 row |
| fuzzy `reprot` | `report.txt` |
| `big.zip` listed / searched `file` | 13 ms / 14 ms, 5,000 rows; deferred `99`: 13 ms, 50 rows |
| native search `report` over the seed folder | only the loose `src/docs/2024/report.txt`, nothing from inside the archives |
| `hidden-names.7z` deferred, no password / wrong / right | `Unavailable(PermissionDenied)` + `Needed` / + `Wrong { maybe_damaged: true }` / `secret.txt` with the password-protected warning |
| root is a file inside / another archive's path | `Unavailable(Unreadable)` / `Unavailable(Missing)` |

Review fix (mine): the three warning sentences were copied into `search/archive.rs` beside A2's
`folder::archive::warning`. They now live once, as `Entry::warning()` in
`fm-core/src/archive/mod.rs`. A2's `warning` (used by the rows and the preview) and the search
source both call it, so the text can't drift. Gates after the fix: the same counts.

Not changed:
- The warning is a tooltip on search rows, not A2's dimmed row (no search-row style in the look
  module). This is fine for now.
- A deferred first listing doesn't take the job's cancel flag. This only matters for a huge
  archive that has been evicted from the four-entry cache; `big.zip` lists in 13 ms.

Live run: `/tmp/gimbal-p2bj/run.sh` (the brief's checks 1–7, plus the 7z with hidden names).
