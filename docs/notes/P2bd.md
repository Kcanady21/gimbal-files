# P2bd: archives A2, browsing zip, tar and 7z

Written 2026-11-29 against the shared checkout. No live run was made; Kyle's
instance was assumed to be running, so the only GTK work ran through the
subprocess regression with scratch `XDG_*` folders.

## What was built

- **An archive location is still a `PathBuf`.** `~/Downloads/a.zip/docs/2024`
  runs through the archive file. `Tab` gained no field: `Tab.folder`, Back,
  Forward, Up, the session and the path bar keep using the paths they already
  had. `fm_core::archive::split_location` is the pure split; `split_path` and
  `locate` are the two filesystem wrappers.
- **Entering.** `file.open` detects an archive by name plus first bytes (A1's
  `ArchiveKind::detect`) and calls `nav_go_path`, so the archive is an ordinary
  navigation. A single selected archive enters only when it is the only item.
  A `.rar` or a file A1 cannot read launches with its default app as before.
  The path bar accepts an archive's own path and any through-path. In an
  administrator tab `file.open` and `nav.go` deliberately skip this branch, so
  an archive still opens with its default app there.
- **Leaving.** Up from an archive's root lands beside the archive and selects
  it. Up from a folder inside the archive is ordinary `Path::parent`; Back and
  Forward cross the boundary because the history is only paths.
- **Listing.** `FolderView` keeps its `DirectoryList`, hidden filter,
  `SortListModel`, `MultiSelection` and both presenters. For an archive
  location the filter's base model is a `gio::ListStore` of synthetic
  `gio::FileInfo`s from `ArchiveIndex::children(inner)`. Everything downstream
  is unchanged: grid, list, every sort (including Created, which shows `—`),
  hidden filtering and dimming, selection, rubber band and keyboard movement.
- **Off the GTK thread.** `archive::list` runs on one `std::thread` per load;
  the result comes back over an `mpsc` channel polled from a 30 ms GLib timer.
  An `Arc<AtomicBool>` cancel token is set when the tab navigates away, closes
  or the view is released. The archive's error sentence is shown in the view,
  never a dialog, with a Back button.
- **Cache.** `folder::archive::Cache` keeps the four most recent
  `(path, size, mtime)` keys. Moving between folders in one archive is a
  `children` lookup, not a re-list. The cache lives on `Process`.
- **Watcher.** A `gio::FileMonitor` on the archive file drops its cache entry
  and re-reads the open view after a 200 ms debounce. If the inner folder is
  gone from the fresh index the tab goes to the archive's root; if the archive
  file itself is gone the view shows its error state.
- **Read-only.** `folder::archive::route` is the pure route, modelled on
  Trash's `PageRoute`. Writes are refused with "Archives are read-only in
  Gimbal."; copy, copy-to-clipboard, Properties and Open With inside are
  refused with "Extracting from archives comes in a later update."; search
  says it comes later. Navigation, tabs, groups, views and selection are
  allowed.
- **Menus.** An archive row's item menu has Open only for a folder. The
  empty-space menu has New Tab, New Window, Refresh, Switch to Grid/List View,
  Show/Hide Hidden Files and Settings — no New Folder, New File, Paste, Pin,
  Disk Usage, Undo or Properties.
- **Preview.** A selected entry shows its name, size and type from the cached
  `Entry`, plus a warning sentence when it has one. No worker read and no
  monitor are started; the through-path is never opened as a file.
- **Header.** The path bar shows the through-path, the pill shows the current
  folder or the archive's file name at its root, and an archive tab carries a
  package icon and accent-coloured border in the pill (and an accent row in
  the accordion). The search button is disabled with the reason as its
  tooltip.

## The location, and every place that assumed a real folder

`Tab.folder` remains one `PathBuf`. The split is pure:

```rust
pub fn split_location<F>(path: &Path, is_archive_file: F) -> Option<(PathBuf, PathBuf)>
where F: FnMut(&Path) -> bool;
```

It walks prefixes from the root, stops at the first one the callback calls an
archive, and returns the rest as the inner path. A trailing slash means the
same components; a nested `a.zip/b.zip/x` stops at `a.zip` and leaves
`b.zip/x`; a folder named `folder.zip` is not an archive; a missing path is not
one. The callback keeps the rule testable without a filesystem.

Two wrappers:

- `locate(path)` uses A1's `is_archive_file` (regular file + first 512 bytes +
  name refinement). Entering, the path bar and session restore use it.
- `split_path(path)` uses "first prefix that is a regular file" and no magic.
  The view uses it so a damaged archive that was already open keeps its
  archive error state instead of GIO's "not a folder". A tab can only be at a
  regular file through an archive root, so this is not ambiguous in practice.

Places found and guarded:

| Place | Before | Now |
|---|---|---|
| `session::load` in `app.rs` | `Path::is_dir` | `session_location_exists`: `is_dir` or `archive::locate` |
| `nav.go` in `app.rs` | `is_dir` / `is_file` only | `!focused_admin && archive::locate` enters the archive/through-path |
| `header.rs` path entry | `target.exists()` | also accepts `locate` or a non-empty `split_path` inner |
| `FolderView::set_folder` | always `DirectoryList` on a real `gio::File` | archive branch switches the filter's base to the archive store |
| `FolderView::reload` | fresh `DirectoryList` | archive branch drops the cache entry and reloads the same folder |
| `FolderView::release_root` | stopped the folder monitor | also stops the archive worker and monitor |
| `FolderView::open_position` | `folder.join(name)` then `open_path` | archive folder navigates; archive file goes through `file.open` |
| `FolderView` drag source | always offered paths | archive rows refuse with the A3 message |
| `FolderView` size hover | folders start a walk | archive bindings are marked non-folders |
| thumbnails | would read `folder.join(name)` | both request paths return early in an archive |
| `header::view`/`pill_label` | tab folder was displayed | marker via `tab_in_archive`; label already used `file_name()` |
| `record_recent` | every absolute path | archive through-paths are not recorded |
| `nav_up` | `parent()` only | a file root selects itself in the parent |
| right-click menus | real `file_facts` | archive scope from the index |
| `drop_on_folder` | real path validation | `split_path` target refuses before validation |
| preview selection | always a file load | archive summary from the cached index |
| search | filesystem walker | disabled with tooltip and route message |
| picker | already treats archives as files | no change; `file.open` is refused by the picker allowlist |

Deliberately left alone: mount relocation still uses `starts_with`, so an
archive under a removed mount relocates like the folder tree it sits in; the
agent's `TabInfo` simply reports the through-path; `group.open` still requires
real folders, but archive through-paths never enter Recent or a group menu.

## The row source and the synthetic `FileInfo`

`FolderView` gained:

- `archive_store: gio::ListStore` (of `gio::FileInfo`), always alive;
- `archive: RefCell<Option<ArchiveView>>` with the archive path, inner folder
  and, once loaded, `Arc<ArchiveIndex>`;
- `archive_worker`, `archive_poll`, `archive_watch`, `archive_gen` and
  `archive_change_gen`.

On an archive location `show_archive` keeps the real `DirectoryList` but sets
its file to `None`, detaches nothing, and calls
`filtered.set_model(Some(&archive_store))`. On a real folder `show_plain_folder`
sets the model back to the `DirectoryList` and reattaches the folder monitor.
The filter, sorter, selection and both presenters never know which source they
have.

`folder::archive::info_for_entry` sets:

- `standard::name` and `standard::display-name` from `Entry::name()`;
- `standard::type`: Folder, Regular or SymbolicLink;
- `standard::size`: the entry's unpacked size, 0 for a folder;
- `standard::content-type`: `inode/directory`, `inode/symlink`, or
  `gio::content_type_guess(Some(name), None)`;
- `standard::icon`: `gio::content_type_get_icon` for that type, so drag icons
  and default-app icons (P2ar) behave;
- `time::modified` and `time::modified-usec`, plus a `glib::DateTime`;
- `standard::is-symlink` and `standard::symlink-target` where A1 has one;
- `unix::mode`, `unix::device = 0`, `unix::inode = 0` (the grid's size and
  thumbnail identities read these; no worker is started);
- `gimbal::archive-entry`, the lossy inner path for A3 and debugging;
- `gimbal::archive-warning`, A1's sentence for an unsafe, encrypted or
  unsupported entry.

`time::created` is deliberately absent: the Created column shows `—` and the
sorter puts missing creation times last, as it already did.

A symlink row shows the link emblem (`emblem-symbolic-link-symbolic`) and
`inode/symlink`, and is never followed. A warning row is dimmed by the new
`.gl-cell.warn` / `.gl-list-cell.warn` rules using the existing dim token, and
its tooltip is the archive warning. I chose dimming plus a tooltip over a
separate lock emblem because the grid's icon slot already carries the file
type.

The lossy `gimbal::archive-entry` attribute is for convenience. The authority
for non-UTF-8 names is the cached `ArchiveIndex`, reached through
`Process::archive_entry_at(path)` (archive path + inner path).

## Cache, worker, watcher

- `CacheKey` is path + file length + mtime from `std::fs::metadata`.
- `Cache::get` returns only an exact key and promotes it to most recent;
  `insert` drops any older entry for the same path and truncates to four.
- `Cache::latest` is the preview's read-only lookup, ignoring the key because
  the selected row is known to belong to the index already shown.
- `start_archive_load` first asks the cache, then starts
  `std::thread::Builder` with `archive::list(path, &ArchiveLimits::default(),
  cancel)`. The thread sends `(generation, key, Result<Arc<ArchiveIndex>, String>)`.
- `poll_archive_once` runs every 30 ms; a generation mismatch is ignored, and
  the timer stops when no worker is left.
- `watch_archive` monitors the archive file itself. `archive_changed`
  debounces 200 ms, drops the cache entry and starts a fresh load. A missing
  inner folder is redirected to the archive root with `nav_go_path`; a missing
  archive file shows the view error.

## Error state

The old centred error label became a small vertical box holding the label and
a Back button. Both the loading state ("Opening archive…") and an A1 sentence
("This archive is damaged (…)", "This file is not an archive…", a limit
sentence, or an I/O sentence) use it. Back dispatches `nav.back`; the header,
tabs and other commands stay usable. The real-GTK regression builds a
truncated `PK\x03\x04` file and asserts the Back button appears without a
panic.

## Read-only route and menus

`folder::archive::route`:

| Commands | Result |
|---|---|
| `file.trash`, `file.rename`, `file.new-folder`, `file.new-file`, `file.cut`, `file.move`, `file.paste` | refuse, "Archives are read-only in Gimbal." |
| `file.copy`, `file.copy-to-clipboard`, `file.open-with`, `file.set-default-app`, `file.open-as-admin` | refuse, "Extracting from archives comes in a later update." |
| `file.properties` | refuse, "Properties of archive entries comes in a later update." |
| `search.open` | refuse, "Search inside archives comes in a later update." |
| everything else, including `file.open` | allowed; `file.open` itself decides folder-vs-file |

`handle_command` consults it after the Trash page and before any handler can
turn the through-path into a real path. The refusal goes to the status line
and returns `Outcome::Failed`, like Trash's route.

`file.open` inside an archive navigates when the selected `Entry` is a folder
and refuses with the A3 sentence for a file, a nested archive, or a mixed
selection. Outside an archive, one selected detectable archive enters; several
selected items launch exactly as before. Drag out is refused in both the grid
and list drag sources.

Item menu and empty-space menu are new pure functions in `fileops/menu.rs`
with tests; the app builds `ItemInfo` from the cached index in archive tabs.
Properties inside an archive was **not** built: `properties.rs` is outside this
brief's output list, so the route refuses it and the item menu omits it. That
is the one place where the brief offered a choice and A2 took the smaller one.

## Search and preview

- **Search is disabled in archive tabs.** The header search button is
  insensitive with "Search inside archives comes in a later update." as its
  tooltip, and `search.open` is refused. A name match over `ArchiveIndex` is
  cheap, but the search page and worker are built around the filesystem walker;
  wiring a second result shape was not worth A2's risk.
- **Preview** intercepts a `Selection::File` whose path splits inside an
  archive before `fm_core::preview` starts a load. It clears any old document
  state, then shows the entry's name, size (or "Folder"), type, and warning;
  the title is the name and the status says "Inside a.zip". No monitor, no
  image worker, no PDF render and no read of the through-path. If the process
  cache no longer has that archive (the four-entry bound), it still shows the
  name and a generic "File" type, without a size.

## Session, admin tabs and the picker

- Archive tabs are ordinary tabs and are saved. On restore the callback is
  `session_location_exists`: an existing directory or `archive::locate`.
  A missing or damaged archive therefore takes the existing missing-folder
  fallback (nearest existing ancestor or home) with one
  `SessionProblem::MissingFolder`. A session test round-trips a through-path
  and asserts the fallback.
  Restore's check is name plus magic, not a full listing: a file that still
  detects as an archive but whose contents are damaged restores and shows
  A1's error state instead of being thrown away. A file that no longer detects
  at all falls back. Reading every restored archive's index at startup would
  block the GTK thread, which the brief forbids.
- Administrator tabs are not saved, as before. An archive path in an
  administrator tab is not entered: `file.open` and `nav.go` check
  `focused_admin` first, and the archive file opens with its default app.
- The portal picker was not changed. `file.open` is not in its allowlist, and
  `picker::open_path` already accepts a file instead of navigating. Typing an
  archive through-path in the picker fails its existing `exists()` check.

## Tests and gates

New tests:

- **fm-core `archive`:** the pure split (plain folder, archive root, inside,
  trailing slash, nested archive, folder named `.zip`, missing, non-UTF-8) and
  the filesystem wrappers (real zip, folder named `.zip`, plain `.zip`,
  damaged through-path). Count: 41 archive tests passed.
- **fm-core workspace:** Up from a file/archive root selects the archive; Up
  from a folder inside the archive does not select the child; Back and Forward
  cross the archive boundary.
- **fm-core session:** an archive through-path survives save/load when the
  caller says the location exists, and falls back with one problem when it
  does not.
- **fm-ui `folder::archive`:** cache key and four-entry bound; file, folder,
  synthesised folder, symlink, encrypted and unsafe `FileInfo`s; the route for
  every catalogue command; every menu command is in the registry.
- **fm-ui menus:** archive item and empty-space menus and their exact shape.
- **fm-ui app:** an archive is entered only outside an administrator tab and
  the picker; a `.rar` is not entered.
- **fm-ui header:** a tab at an archive gets the archive pill marker and the
  search-disabled state.
- **fm-ui view:** the real-GTK child-process regression builds `.zip` and
  `.tar.gz` with A1's `create`, checks grid rows, hidden files, list rows,
  entering `docs`, Up twice to the scratch folder with `sample.zip` selected,
  and a truncated zip's error sentence plus Back button.

Gates, from `$PROJ` with `PATH="$T:$PATH"` and the 1.95.0 toolchain,
`scripts/check.sh` printed `all checks passed` [observed]:

- `cargo fmt --all --check` — clean.
- `cargo clippy --workspace --all-targets -- -D warnings` — clean.
- `cargo test --workspace` — 1278 passed, 0 failed, 34 ignored:
  fm-agent 23, its socket integration 16, fm-cli 13, fm-core 611 + 6 + 11
  (1 + 6 + 11 ignored), fm-ui 598 (16 ignored).
- `cargo build --workspace --release` — finished.
- `cargo deny check` — `advisories ok, bans ok, licenses ok, sources ok`.

The archive regression and the existing list regression both passed inside
that run. No dependency or `Cargo.lock` entry was added.

## API citations

- `gio-0.22.10`: `FileInfo::new` at `src/auto/file_info.rs:20`; the setters used
  (`set_name`, `set_display_name`, `set_file_type`, `set_size`,
  `set_content_type`, `set_icon`, `set_modification_date_time`,
  `set_attribute_*`, `set_symlink_target`) at `:334-573`.
- `gio-0.22.10`: `content_type_get_icon` at `src/auto/functions.rs:158`;
  `content_type_guess` is the existing P2ar path.
- `glib-0.22.10`: `DateTime::from_unix_utc` for the modification time.
- `fm-core`: `archive::split_location` and `locate`/`split_path` in
  `crates/fm-core/src/archive/mod.rs`; `ArchiveIndex::children` and `entry` in
  `archive/index.rs`; `ArchiveKind::detect` in `archive/detect.rs`.
- Trash's route is `crates/fm-ui/src/trash.rs:73-130`; A2's is
  `crates/fm-ui/src/folder/archive.rs`.
- `gio::File::monitor_file` is used for the archive watch, matching the
  existing preview monitor pattern rather than `DirectoryList`'s internal one.

## What needs a live session

Kyle's main instance was not launched. Claude's live checks are the brief's
eight, and especially:

1. Double-click and Enter on `.zip`, `.tar.gz` and `.7z` in **grid** and
   **list**, with icons, sort order, path bar, pill label and archive marker.
2. Back/Forward inside and across the boundary; Up from the root lands beside
   the archive with it selected, in a single tab and in split tiles.
3. A several-thousand-entry archive: the window stays responsive while the
   worker lists, and moving between its folders is instant.
4. Rename, Delete, New Folder, Paste and a drop each show the one read-only
   sentence; Copy and drag out show the A3 sentence.
5. A damaged archive shows the sentence and Back; the tab keeps working.
6. Restart with an archive tab and then delete the archive: the tab returns,
   then falls back cleanly with one session problem in the log.
7. Show hidden files inside an archive, including after moving between its
   folders.
8. A `.rar` and an archive in an administrator tab still open with their
   default app; the picker still returns archives as files.

Worth watching specifically:

- The drag-out message appears while the drag is being prepared (the source
  returns no content); a pointer drag should simply not start.
- Preview of an entry relies on the four-entry index cache; if the cache was
  evicted the size is omitted by design.
- The archive watch is one `GFileMonitor` per open view; several tabs on one
  archive each debounce their own reload. The cache key check still prevents
  stale rows when a hidden tab returns.
- The pill marker uses `package-x-generic-symbolic`; if Kyle's icon theme does
  not have it the label still shows, just without the icon.

## Changes outside the brief's output list

None. `folder/mod.rs` gained `pub mod archive;`, which is the listed
`folder/mod.rs`. The new tests add only scratch folders under `/tmp/gimbal-*`
and, in the real-GTK child, scratch `XDG_*` folders. No file under `/tmp` is
left behind by a passing run.

One process slip: a single read-only `git diff --stat` ran as part of a
formatting command. It changed nothing, and no other git command was run.

---

## Claude's review (Nov 29)

**Gates:** `scripts/check.sh` passed with 1278 passed, 0 failed and 34 ignored, both before and after my fix. **[observed]**

**What I read and agree with:**
- **Location:** the through-path design keeps `Tab`, the history and the session unchanged.
  `split_location` is pure, and the table of places that assumed a real folder is thorough.
- **Read-only route:** it runs in `handle_command` before any handler, and it's skipped on the
  Trash page and in admin tabs. It is conservative: while the focused tab is inside an archive, a
  write command is refused even if its `paths` point elsewhere (for example from the agent). I
  accept that for A2. **[read]**
- **`file.open`:** enters a single detectable archive only, never in the picker or an admin tab.
  Inside an archive, a folder navigates and a file is refused with the A3 sentence.
- **Restore:** it checks only the name and magic bytes, so startup never lists an archive on the
  GTK thread. A damaged-but-detectable archive restores and then shows the error state. That's
  the right trade.
- **Preview and `split_path` callers:** every `split_path` caller either needs a non-empty inner
  path or checks `is_dir` first. A plain file selection outside an archive therefore never takes
  the archive branch. **[read]**

**Fix:**
- `is_archive_file` and `split_path` used `symlink_metadata`, so a symlink to an archive (such as
  `~/link.zip` → a real zip) wasn't recognised, and double-clicking it launched the default app.
- Both now use `metadata`, which follows the link. A1's `source::open` already reads through it.
- This is safe: following the link to read the archive is what `File::open` does anyway. Entries
  inside are still never followed.
- Added a symlink case to `the_filesystem_wrappers_tell_an_archive_from_a_name_that_looks_like_one`.
  The archive tests passed (41).
- I also removed a duplicated paragraph in these notes.

**Left as is:**
- Each open view has one `GFileMonitor` and its own debounce, as the notes say.
- Search and Properties inside archives are refused for later, as allowed by the brief.

**Live run:** `/tmp/gimbal-p2bd/run.sh`.
- It uses test archives in `/tmp/gimbal-p2bd/seed`: zip, tar.gz, 7z (made with A1's `create`), a
  5,000-entry zip, a truncated zip, a `.rar` stub and a symlink.
- It covers brief checks 1–7, plus the `.rar` from check 8.
- The admin-tab half of check 8 needs a polkit prompt. If Kyle wants it, it's right-click → Open
  as Administrator on the work folder, then double-click an archive.

**Kyle's live run (Nov 29):** passed, with three points.
- **The disabled search button still looked clickable.** No rule styled a disabled `.gl-icon-button`. I added `.gl-icon-button:disabled` (FG at 0.45, as the menu items and Properties buttons use) and turned off its hover and active backgrounds, with a stylesheet test line.
- **The preview didn't show "Inside …".** It went to the preview's status line, which clears itself after 7 s (`STATUS_MS`). It's now the last line of the entry summary (`render_archive_summary`), so it stays, and the status line is cleared instead.
- **No Open as Administrator on the work folder.** That's by design: the entry only appears for folders the user doesn't own (`menu.rs:140`, `:299`). The re-check uses `/usr/share/usb_modeswitch` (root-owned, contains `configPack.tar.gz`) for the admin-tab half of check 8.
- **Gates:** `scripts/check.sh` passed, with 1278 passed, 0 failed and 34 ignored. Re-check script: `/tmp/gimbal-p2bd/recheck.sh`.
