# P2bg — archives: Properties inside an archive

Written 2026-11-29 against `main` at `5a0caf3` (`v0.2.0`), after A2 (`P2bd`), A4
(`P2be`) and A3 (`P2bf`). No git command was run, the app was not launched, and
no dependency was added [observed: no git/app commands in this session].

## What was built

`file.properties` now opens the Properties window inside an archive:

- for one row, a read-only window with Type, Size, Packed (when the format
  records it), Modified, permissions, Inside and notes;
- for several rows, the same multi-item window real files get, with the summed
  size and packed size from the index;
- for empty space, a window describing the archive as a whole: Format,
  Archive file, Contents, Compression, encrypted count and the archive file's
  own Modified time.

An ordinary folder's Properties on a real archive file is unchanged, except
that Format and Contents are added when that archive is already in A2's
four-entry cache. The index is never read for that case: if the cache has been
evicted the rows are left out [read].

The route changed from `Refuse(PROPERTIES_LATER)` to `Allow`, `PROPERTIES_LATER`
was removed, and both archive menus gained Properties.

## Rows for one entry, and where each value comes from

The facts are built purely by `folder::archive::entry_facts(index, archive,
entry)`; the renderer in `properties.rs` only lays them out.

| Row | Value | Source |
| --- | --- | --- |
| (header) | icon and name | `content_type_for(entry)` for the icon; `Entry::name()` for the text |
| Type | "Folder"; "Symbolic link to <target>" (or "Symbolic link" when the format keeps no target); otherwise GIO's description of `content_type_for` | `Entry::kind`, `Entry::link_target`, `folder::list::type_text` |
| Link target | the target, when the format records one | `Entry::link_target` |
| Size | `file_size_text(entry.size)` for a file; `folder_size_text(total, contents, false)` for a folder | `Entry::size`; for a folder, `archive::folder_totals(index, entry.path)` |
| Packed | `"<size> packed (<n>%)"` | `Entry::packed_size` for a file; the folder's packed total for a folder |
| Modified | local date and time, or "—" | `Entry::modified` through `properties::date_text` |
| Owner / Group permissions, Executable, Mode | `properties::permissions(mode, is_dir)` | `Entry::unix_mode` |
| Permissions | "Not stored", only when there is no mode | `Entry::unix_mode == None` |
| Inside | `photos.zip › docs/2024` (just `photos.zip` at the root), a link that opens that folder inside the archive in a new tab | the archive's display name and the entry's parent inner path |
| Notes | "Encrypted: extracting needs a password."; A2's unsafe/unsupported sentence; "Added by Gimbal: the archive doesn't list this folder itself." | `Entry::encrypted`, `archive::warning`, `Entry::synthesised` |

Left out exactly as the brief says: Opens With, Disk, Created, Accessed, the
Owner and Group names, and every edit control.

**Owner and group.** The Owner and Group rows that name a user are omitted,
because the archive's owner fields are not this system's users. The three
permission rows still describe the stored mode bits through the existing
`properties::permissions` helper; that is what "from `unix_mode` through
`permissions`" asks for. A link's own mode is shown when the format stores one;
it is not treated as a broken-link case because an archive link is never
followed [read].

**Packed size for 7z.** A1's `Entry::packed_size` is `Some` only for zip; tar
and 7z build it as `None` (`zipfmt.rs:66`, `tarfmt.rs:81`, `sevenzfmt.rs:90`).
sevenz-rust2 exposes a compressed size only on the first file of a solid block,
so a per-entry 7z row would be wrong for every other file in the block. The
brief's parenthetical names zip and 7z, but with A1's index only zip has a
value; 7z therefore behaves like tar and leaves the row out [read]. If Kyle
wants a 7z Packed row, it needs an A1 change first.

**Folders.** `folder_totals` walks the index folder by folder, never the
archive: it adds each child file's `size` and counts non-folders as files and
folders as folders. It counts symlinks as files (the multi-item `item_count`
already treats a non-folder as a file) and reports `packed` only when every
file under the folder records one. A folder with no files has no Packed row
[read].

**Unsafe entries.** `ArchiveIndex::entry` refuses an unsafe stored name, so
`folder::archive::entry_at` falls back to the root's unsafe children and matches
the exact stored path. The Inside row points at the archive root for such an
entry, never at a `..` path outside the archive [read].

## Several entries

`multi_facts` builds `SummaryItem`s from the selected entries and reuses
`properties::item_count` and `properties::type_tally`. The Size row is the sum
of each entry's effective size (a folder contributes its recursive total), shown
with `format_size`. Packed is the sum only when every selected entry's packed
size is known; otherwise the row is omitted, rather than showing a total that
silently misses an entry. Inside is the selected entries' shared inner folder,
so it is the same `photos.zip › docs` link as one row [read].

## The archive-level window

`archive_background_menu` passes the archive's real path as the `paths`
argument. The `file.properties` handler sees the focused tab is inside an
archive and that the one path is the archive itself, and calls
`show_archive_summary`. Its rows:

| Row | Value | Source |
| --- | --- | --- |
| (header) | archive icon and file name | the name's guessed content type |
| Format | `ArchiveKind::label()` | `ArchiveIndex::kind` |
| Archive file | real path, a link that opens the folder holding it in a new tab, then "— <size>" | the path plus `std::fs::metadata().len()` |
| Contents | `"<size> — N files, M folders"` | `archive::archive_totals(index)` and `properties::folder_size_text` / `contents_text` |
| Compression | "Compressed to N% of its contents" | unpacked total ÷ the archive file's size, through `properties::compression_text` |
| Encrypted entries | the count, only when there is at least one | `Totals::encrypted` |
| Modified | the archive file's own time | `std::fs::metadata().modified()` |

The archive's own metadata is a stat on the GTK thread. The index is not read
for it: the summary uses the cache, or the asynchronous fallback below [read].

## Reaching the index without a second read

`Process::archive_cache()` is A2's `folder::archive::Cache`. The handler asks
`latest(&archive)`, which is the same key-ignoring read the preview uses (the
tab has already listed the archive). If it hits, the window renders
synchronously. If A2's four-entry cache has evicted it, `show_archive` opens the
window with "Reading the archive…" and starts one `std::thread` running
`fm_core::archive::list`, polled every 30 ms from a local timeout, the same
shape as A2's listing worker. When the result arrives it is inserted into the
cache and the window is rebuilt; a destroyed window sets the cancel token. An
error shows A1's `Display` sentence in the window [read].

A tab inside an archive has already listed it, so the synchronous path is the
normal one; the worker only covers an evicted cache. No path reads an archive
on the GTK thread, and no path reads it twice: the one worker read is cached
for the next Properties window.

## Route and menus

`folder::archive::route`:

| Command | Before | After |
| --- | --- | --- |
| `file.properties` | `Refuse(PROPERTIES_LATER)` | `Allow` |
| everything else | unchanged | unchanged |

`PROPERTIES_LATER` had no other user and was removed. The route test still asks
every command in the catalogue for an answer and now lists `file.properties`
among the allowed commands [read].

Menus (`fileops/menu.rs`):

- `archive_item_menu`: **Properties** is last, after Extract To…
  (`Open`, (`Open With` for a file), `Copy`, `Extract To…`, `Properties`).
- `archive_background_menu`: **Properties** is the last entry, after
  Settings…, carrying the archive's real path as `paths`.

The background row is after Settings…, as the brief says. The folder background
menu puts Properties before Show Hidden Files and Settings, so this is the one
place the archive menu's order differs from the folder menu's [read].

## Tests

New pure tests in `fm-core`:

- `archive/stats.rs`: a folder and the whole archive total the right bytes,
  files and folders; tar has no packed total; a folder with no files has none;
  the encrypted fixture's entries are counted.
- `properties.rs`: `contents_text`, `packed_size_text`, `compression_text` and
  `inside_text`, including the empty/zero cases.

New pure tests in `fm-ui`:

- `folder::archive`: one file; a folder's totals from the index; a link's
  target; an encrypted entry's single note; a synthesised folder; an entry
  with no mode or time; tar's missing Packed row; the archive summary; a
  several-entry sum. The indexes are built with A1's `create` on scratch
  folders, and the encrypted fixture is A1's `fixtures/enc.zip`.
- `fileops::menu`: the archive item menu's new shape and the background menu's
  Properties row carrying the archive path.
- `properties`: one real-GTK outer/inner regression with scratch `XDG_*`
  folders. It builds `sample.zip` with a 3,000-byte `pics/large.txt`, shows the
  window for that row, and finds Size ("3000 bytes"), Packed ("packed (") and
  Inside ("sample.zip › pics").

### Gates [observed]

From `$PROJ` with `PATH="$T:$PATH"`, `scripts/check.sh` printed
**`all checks passed`**:

- `cargo fmt --all --check` — clean;
- `cargo clippy --workspace --all-targets -- -D warnings` — clean;
- `cargo test --workspace` — **1326 passed, 0 failed, 37 ignored**: fm-agent 23
  + 16 socket, fm-cli 13, fm-core 645 + 6 + 11 (3 + 6 + 11 ignored), fm-ui 612
  (17 ignored). This brief's new passing tests are 4 archive stats + 4
  properties helpers + 9 archive facts + 1 real-GTK Properties; the new
  ignored one is that regression's inner child.
- `cargo build --workspace --release` — finished;
- `cargo deny check` — `advisories ok, bans ok, licenses ok, sources ok`.

One full-suite run earlier hit the existing portal save-dialog regression
(`expected "Untitled.odt", got "d.odt"`); it passed alone twice afterwards and
passed in this check run. It is a timing flake in that unrelated picker test
[observed].

No test left a file under `/tmp`; the real-GTK outer removes its scratch and
the inner removes its own.

## API citations

- `gtk4-0.11.5:src/auto/link_button.rs:40` — `LinkButton::with_label`; `:107`
  — `connect_activate_link`; `gtk4-0.11.5:src/auto/button.rs:408-411` —
  `ButtonExt::label`, used by the test to read a link's text.
- `gio-0.22.10`: `content_type_guess` and `content_type_get_description` are the
  existing A2/type-column paths.
- `fm-core`: `archive/stats.rs` (`Totals`, `folder_totals`, `archive_totals`);
  `archive/mod.rs` re-exports them; `properties.rs` (`contents_text`,
  `packed_size_text`, `compression_text`, `inside_text`, `NOT_STORED`,
  `INSIDE_SEPARATOR`).
- `fm-ui`: `folder/archive.rs` (`entry_at`, `ArchiveEntryFacts`,
  `ArchiveMultiFacts`, `ArchiveSummaryFacts`, `entry_facts`, `multi_facts`,
  `summary_facts`); `properties.rs` (`show_archive_entries`,
  `show_archive_summary`, `render_archive*`, `start_archive_index`).

## What needs a live session (Claude's checks)

The app was not launched. The brief's six checks still need a live run:

1. Inside `sample.zip`, right-click `pics/large.txt` → Properties: Size
   "3,000 bytes", Packed with a ratio, Modified, permissions and Inside
   "sample.zip › pics". Click Inside: a tab opens at `sample.zip/pics`.
2. Properties on the `docs` folder inside: a size and count totalled from the
   archive.
3. Inside `sample.tar.gz`: no Packed row.
4. Inside `secret.zip`: the encrypted note.
5. Right-click empty space inside `sample.zip` → Properties: Format, Contents,
   Compression, the archive file link and its size.
6. Select three rows → Properties: the multi-item count, type tally and summed
   size.

Worth watching in the live run: the Inside link opens a new tab through
`tab.new` with a through-path, the same call Location uses; the archive-file
link opens the holding folder, not the archive; `package-x-generic-symbolic` is
the summary header's fallback icon if GIO has no default app icon for the
archive type.

## Changes outside the brief's output list

None. `fm-core/src/archive/mod.rs` gained `mod stats;` and its re-export, which
is the brief's allowed "small pure helper (folder totals from an index)" in
`archive/`. No dependency, `Cargo.toml`, `Cargo.lock` or `deny.toml` change.
## Claude's review (Nov 29)

**Verdict: approved; two fixes from Claude's headless check below, pending Kyle's live run.**

Gates [observed]: `scripts/check.sh` with 1.95.0 passes, **1326 passed, 0 failed, 37 ignored**
(matches). The portal save-dialog timing flake the agent saw did not recur here.

Read against the brief [read]:
- Facts are built purely (`entry_facts`, `multi_facts`, `summary_facts`) and tested on
  A1-built indexes; the renderer only lays them out.
- The index comes from A2's cache (`latest`). The evicted case reads once on a thread, is
  cancelled when the window closes, and fills the cache. No archive read on the GTK thread,
  and never two reads.
- The archive-level window is selected by the archive's own path in `paths`, which only the
  background menu sends while the tab is inside that archive (tested).
- Leaving Packed out for 7z is right: A1 has no per-entry packed size for solid 7z blocks.
- Inside opens a new tab, like Location does for a real file, rather than moving the current
  tab as the brief said. It's consistent with Location; accepted.
- No files outside the Output list.

Live run: `/tmp/gimbal-p2bg/run.sh` (seven checks, scratch folders, the A2 and A1 seeds).

### Claude's headless check (Nov 29)

Kyle asked me to run the checks. Clicking in Gimbal isn't allowed for me, so a temporary
ignored test (removed afterwards) printed `entry_facts`, `multi_facts` and `summary_facts` for
the live-run seeds (`sample.zip`, `sample.tar.gz`, A1's `enc.zip`) [observed]. Two bugs:

1. **Compression was inverted.** `compression_text(unpacked, archive_bytes)` computed
   `unpacked ÷ archive`, so `sample.zip` (1,271 bytes holding 3,027) said "Compressed to 238%".
   Its test passed the arguments the other way round, so the two agreed with each other and
   both were wrong. Now `archive ÷ unpacked` gives 42%. The tests use the summary's argument
   order and include the seed's numbers.
2. **Zip times were five hours off (A1, P2ay).** `zipfmt.rs` read and wrote DOS time as UTC,
   but Info-ZIP, Windows, 7-Zip and file-roller write the local wall clock. `pics/large.txt` from
   a zip made at 13:44 showed 08:44, while the tar.gz made with it showed 13:44. This also
   affected the list view's Modified column and the times of files extracted from zips. Both
   directions now use the local clock through `glib::DateTime::from_local` and
   `from_unix_local`, and the hand-rolled civil-date helpers are gone. New tests: an
   Info-ZIP-style DOS 13:44 reads as 13:44 local, and a file's time round-trips through all
   four created formats. Not done: reading the extended-timestamp (UT) field, which holds exact
   UTC. zip 9.9.0 only exposes it on a `ZipFile` (a local-header read per entry), and the
   local clock is right for every zip writer above.

After the fixes the probe shows 13:44 for zip and tar entries alike, and "Compressed to 42% of
its contents". Every other value matches the run script's expectations:
- `large.txt`: 3000 bytes, "20 B packed (1%)", mode 0664, Inside "sample.zip › pics";
- `docs`: "13 B — 2 files, 1 folder";
- three rows: "3 items: 1 file, 2 folders";
- the tar.gz entry has no Packed row;
- the encrypted entry has the note.

Gates [observed]: **1328 passed, 0 failed, 37 ignored** (+2 time tests).

Still Kyle's (GUI): the Inside and Archive-file links, the menus, and the windows' look.
