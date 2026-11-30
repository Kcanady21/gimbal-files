# P2bh — archives, dragging and copying out to other apps

Written 2026-11-29 against the shared checkout after P2bg. No git command was run, the app was
not launched, and no dependency, `Cargo.toml`, `Cargo.lock` or `deny.toml` changed
[observed: no git/app commands in this session].

## What was built

`ArchiveExport` is a `gdk::ContentProvider` subclass (`crates/fm-ui/src/archive_export.rs`).
One provider belongs to one drag or one clipboard copy. It always carries the selection as
`GimbalArchiveEntries` through-paths and as `application/x-gimbal-archive-entries`; under the
cap it also offers ordinary file formats. Gimbal's own drops and pastes still read the private
value and run A3's Extract job. Another application asks for a file format, and only then does
Gimbal extract cache copies and hand over their paths.

### The provider and its formats

| Format | Drag | Clipboard | What it carries |
|---|---|---|---|
| `GimbalArchiveEntries` GType | yes | yes | the through-path URIs, synchronously |
| `application/x-gimbal-archive-entries` | yes | yes | one through-path URI per line |
| `text/uri-list` | under cap | under cap | one `file://` cache URI per line, CRLF |
| `x-special/gnome-copied-files` | no | under cap | `copy`, then one cache URI per line |
| `application/x-kde-cutselection` | no | under cap | `0` (a copy, never a cut) |

`offered_mimes` and `content_formats` build that list; `format_text` writes each file format.
`ArchiveEntries` (moved here from `dnd.rs`) is still the boxed private value.

`value(ArchiveEntries)` and the private MIME write are synchronous and never extract. The URI
list, GNOME and KDE writes go through `write_mime_type_future`; the first one starts one
private fileops job, and later requests for the same provider wait for it and reuse the same
`archive-out/<id>` folder (`State::{Idle, Working, Done}`). A second format request from the
same app therefore does not extract twice.

### When extraction happens, and where it runs

Nothing is extracted at drag start or when the clipboard is set. Extraction starts only when
another application calls `GdkContentProvider.write_mime_type_async` for `text/uri-list`,
GNOME or KDE.

It runs as a private `fm_core::fileops::Request::ExportArchiveEntries { archive, entries,
scope }` on the existing fileops worker. I chose the worker queue rather than a dedicated
thread because it brings the ordinary progress row, its Cancel button, the queue, the refusal
path and the report for free; a second thread would have had to duplicate all of them and
invent a second cancellation path. The catch is real and accepted: a drop waits behind any
running file job, and the progress row shows it as waiting. The row says
"Preparing N of M items for another app" (`OpKind::Export`), and Cancel ends the write with an
error. Planning lists the index on the worker; execution uses `extract_one_from_index`, so a
copy lands under its own name (`to/name`), not its whole inner path, and A1's zip-slip, limit,
link and temp-and-rename rules apply unchanged.

The provider's report becomes `Result<ExportFiles, String>`: the files that were written, or
A1's first refusal sentence. A refused entry is left out; if none is left, the write fails and
the status line shows the sentence (`export_outcome`, `deliver`). A cancelled export removes
its `<id>` folder in `execute_export_archive_entries`. The provider holds no GTK widget and no
`RefCell` borrow across the async write; it holds the paths, a `Weak<Process>` and the window
id.

### How Gimbal's own targets keep the private type

`dnd::make_target` now names the GTypes in the order
`[GimbalArchiveEntries, GdkFileList]`. `GtkDropTarget` asks
`gdk_content_formats_match_gtype`, which scans the target's own GTypes in order
(`gtk-4.22.4:gtk/gtkdroptarget.c:326`, `gdk-4.22.4:gdk/gdkcontentformats.c:432-448`). The
provider's formats contain the private GType and never `GdkFileList`, and `text/uri-list` is a
MIME type, never a GType, so a local drop resolves to `GimbalArchiveEntries`, reads it through
the local `get_value` path and starts no export. A real-GTK test asserts the match and that the
private value/write leave `archive-out` empty.

The clipboard reader still checks `application/x-gimbal-archive-entries` first
(`clipboard.rs:303`), so Ctrl+V in Gimbal is A3's Extract job. A real clip is never touched by
a test.

### The cap

`EXPORT_CAP_BYTES = 1 GiB` (`archive_export.rs:37`) is measured from the archive view's
already-loaded index: a file counts `Entry::size`, a folder counts `folder_totals`. Over it,
`offered_mimes` drops to the private type alone, exactly A3's old offer, and the status line
shows "Too large to hand to another app; use Extract To… first." at drag start or clipboard
write. If the index was not in the view's cache, the provider keeps the private type only but
stays quiet, because the size was not measured.

To raise the cap, change that one constant (or read a config setting there). A1's own
`ArchiveLimits` still bound the extraction; the cap only decides which formats are offered.

### The cache and the sweep

`archive-out/` sits beside `archive-open/` under `$XDG_CACHE_HOME/gimbal-files/`, one
`<id>` folder per provider, using the same `<pid>-<nanos>-<n>` id. `clean_archive_cache`
is the old sweep generalised to either root: it refuses a symlinked root or parent, canonicalises
each candidate, removes only direct children with an id-shaped name, and only after 24 hours.
`clean_archive_caches` sweeps both; the UI startup thread and every open/export on the worker use
it. The tests cover both roots, the foreign name and the symlinked root.

The copies keep the archive's ordinary mode from A1's extract (0644, plus the archive's
executable bits), not A3's read-only `0444` open copy.

### What changes for A3

- A3's "drag README.txt onto Zen: refused" is now "the other app is offered the file".
- A drag dropped inside Gimbal or cancelled without a file-format request still extracts
  nothing; only the private value was read.
- Dropping archive entries on Trash, a pin or another archive is still refused as A3 had it.
- The A3 drag test that asserted the absence of `text/uri-list` now asserts its presence under
  the cap; the pure `offered_mimes(true, …)` test keeps the over-cap absence.

## Tests

Pure fm-ui tests: the format list with and without the cap and for drag versus clipboard; the
cap arithmetic from a real index (file, folder, sum, missing); URI/GNOME/KDE text; and
`export_outcome` leaving a refused entry out of the hand-over list.

Real-GTK tests run through outer tests with scratch `XDG_CONFIG_HOME`, `XDG_STATE_HOME`,
`XDG_DATA_HOME` and `XDG_CACHE_HOME`:

- `real_archive_export_hands_copies_to_another_app`: reading the private value and writing the
  private MIME extracts nothing; the drop target matches the private GType; `text/uri-list`
  writes URIs under `archive-out/` with the archive's bytes and mode; a second request reuses
  the folder; GNOME's format uses the same copies; a folder entry lands with its own name and
  its child.
- `an_all_refused_export_fails_with_a1s_sentence`: an encrypted-only selection fails with A1's
  "password-protected" sentence and leaves no folder.
- `a_cancelled_export_leaves_no_folder`: the worker pauses at the plan boundary, the test
  cancels the job, and the write fails with no `archive-out` folder left.

fm-core: `an_all_refused_export_plan_shows_a1s_sentence`; the sweep test now runs both roots.

### Gates [observed]

`./scripts/check.sh` with the 1.95.0 toolchain printed `all checks passed`:
`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace`, `cargo build --workspace --release`, `cargo deny check`
(`advisories ok, bans ok, licenses ok, sources ok`).

`cargo test --workspace`: **1337 passed, 0 failed, 40 ignored** — fm-agent 23 + 16, fm-cli 13,
fm-core 648 + 6 + 11 (3 + 6 + 11 ignored), fm-ui 620 (20 ignored). New ignored tests are the
three export inner tests; the others are pre-existing (trash/compress/portal children etc.).

## API citations

- `gdk4-0.11.5:src/subclass/content_provider.rs:12-44` — `ContentProviderImpl`'s
  `formats`, `value` and `write_mime_type_future`; `:262-274` — the class hooks. The provider's
  own code contains no `unsafe`; the crate's subclass hooks do.
- `gio-0.22.10:src/gio_future.rs:16-47` — `GioFuture`/`GioFutureResult`, used to resolve the
  provider's write from the worker's main-thread report.
- `gtk-4.22.4:gtk/gtkdroptarget.c:290-337` — a local drop reads `get_value` for the first
  matching GType; `:326` is `gdk_content_formats_match_gtype`.
- `gdk-4.22.4:gdk/gdkcontentformats.c:432-448` — the first GType in the target's own order
  that the provider also contains wins; `text/uri-list` is not a GType.
- `gtk-4.22.4:gdk/gdkcontentserializer.c:1045-1050` — a `GdkFileList` would add
  `text/uri-list`; the archive provider does not use one.
- `fm-core` [read]: `fileops/mod.rs:125` (`Request::ExportArchiveEntries`), `:3111`
  (`export_refusal`), `:3143` (`plan_export_archive_entries`), `:3973`
  (`archive_export_cache_root`), `:4000` (`clean_archive_cache`), `:4041`
  (`clean_archive_caches`), `:4066` (`execute_export_archive_entries`).
- `fm-ui` [read]: `archive_export.rs:37` (`EXPORT_CAP_BYTES`), `:69` (`offered_mimes`), `:82`
  (`content_formats`), `:93` (`unpacked_bytes`), `:108` (`uri_list_text`), `:187`
  (`formats`), `:208` (`write_mime_type_future`), `:291` (`ArchiveExport::new`), `:368`
  (`deliver`), `:393` (`start_export`); `fileops/mod.rs:207` (`submit_export`), `:878`
  (`export_outcome`); `dnd.rs:1136` (`make_target`); `folder/view.rs:3478`
  (`archive_export_content`); `clipboard.rs:210` (`write_archive_entries`); `app.rs:5096`
  (clipboard write).

## What needs a live session (Claude's checks)

Kyle's instance was not launched. All six checks in the brief still need a live run:

1. Drag `README.txt` from `sample.zip` onto Zen: Zen gets the file. Watch this one in
   particular: the provider offers `text/uri-list`, not GTK's portal types, so a Flatpak Zen
   whose mounts exclude `~/.cache/gimbal-files/archive-out` may still refuse it. That is the
   brief's format decision, not a test failure; if it happens, the follow-up is a portal
   `FileTransfer` export, not a change to this provider.
2. Drag `docs` onto Nautilus or the desktop: a copy of the folder lands.
3. Drag `README.txt` onto a text editor: it opens the cache copy.
4. Ctrl+C on two entries and paste in another app's file dialog or manager: both arrive.
   Paste in a Gimbal folder: A3's Extract job runs ("Extracted 2 items").
5. Drag inside Gimbal (onto another tab): nothing appears under
   `~/.cache/gimbal-files/archive-out`.
6. An archive over 1 GiB unpacked: the "too large" sentence appears and other apps refuse the
   drop.

Also worth watching: the first file-format request waits behind a running fileops job, and the
progress row's Cancel for an export.

## Changes outside the brief's output list

- `crates/fm-ui/src/preview.rs:3032`: `PreviewPanel::guard_close` was `pub` while `CloseGuard`
  is `pub(crate)`, which `cargo clippy -- -D warnings` rejected on the 1.95.0 toolchain. It is
  now `pub(crate)`; nothing outside `fm-ui` can call it (the crate is a binary).
- `crates/fm-ui/src/main.rs`: `mod archive_export;`.
- `crates/fm-agent/src/protect.rs`: an export reads only the archive; its copies live in
  Gimbal's cache, so the request checks the archive source like `OpenArchiveEntry`.
- `crates/fm-ui/src/dnd.rs`: `make_target` is `pub(crate)` for the real-GTK test; the moved
  `ArchiveEntries` type and the removed `archive_content_for`.
- `crates/fm-ui/src/fileops/mod.rs`: the export waiter map, `submit_export`, `ExportFiles`,
  and `export_outcome`.

## Claude's review (Nov 29)

**Verdict: approved with one fix, pending Kyle's live run.**

Gates [observed]: `scripts/check.sh` with 1.95.0 passes before and after the fix, **1337 passed,
0 failed, 40 ignored** (matches).

Read against the brief [read]:
- `ArchiveExport` offers the private GType and MIME type always, and `text/uri-list` (plus
  GNOME/KDE on the clipboard) only under the cap. The value and private-MIME reads never
  extract.
- One extraction per provider (`Idle → Working → Done`): waiters queue on the first request,
  and later requests reuse the result.
- Drop targets list `GimbalArchiveEntries` first. GTK's `match_gtype` scans the target's own
  order, so a local drop reads the private value and never requests a file format. A real-GTK
  test asserts this, and that `archive-out` stays empty.
- The export is a private fileops request with the progress row and Cancel. The agent
  documented the queue-wait tradeoff and I accept it. The sweep was generalised, and both roots
  are tested with the symlinked-root and foreign-name guards. Copies keep the archive's modes.
- The out-of-list files (`main.rs`, `protect.rs`, the `preview.rs` visibility fix) are each
  needed and listed.

Fix:
1. **The URI write could freeze the window.** `write_text` called `OutputStream::write_all`
   synchronously on the GTK thread. The stream is a pipe to the other app, so a URI list
   bigger than the pipe buffer (64 KiB, roughly 600+ entries) and a slow reader would block
   Gimbal until the other app drained it. Both write paths (the private MIME type and the file
   formats) now go through `write_then_resolve`: `write_all_future` spawned on the main
   context, resolving the provider's future when it completes, as GTK's own providers do. The
   export tests (real-GTK, with a memory stream) pass unchanged.

Live run: `/tmp/gimbal-p2bh/run.sh`. Six checks: Zen, a text editor, Nautilus drag and paste
into a scratch folder, Gimbal-internal drag and paste with no export, and the over-cap
sentence on a 1.2 GB-unpacked zip of zeros.

### Kyle's live run (Nov 29)

All six checks passed. The second `pics` drag into `inside-gimbal` got the conflict prompt
because step 4's paste had already put `pics` there. That's correct: a Gimbal drop is A3's
Extract job. The log [observed] shows exports only for the Nautilus drag (`docs`) and the
Nautilus paste (two items), each extracted once. The two Gimbal-internal drags made no
`archive-out` folder. The over-cap drag ended with no action, and there were no panics.
