# P2bq: a .docx opens in its app, not as a folder

Built by Claude on 2026-12-10 from `ce2b46d`, from Kyle's report the same day: double-clicking a
.docx showed `_rels`, `docProps`, `word` and `[Content_Types].xml` instead of opening Wordcraft;
right-click → Open With → Wordcraft worked.

## Cause

- **[read]** `ArchiveKind::detect` (`crates/fm-core/src/archive/detect.rs`) calls anything that
  starts with zip bytes a `Zip`, whatever its name. `is_archive_file` uses it, and both open
  paths (`App::open_path` and `file.open` through `may_enter_archive`) entered any such file as a
  folder before asking for its default app.
- **[observed]** `xdg-mime query default` for the .docx type gives
  `ai.storyteller.wordcraft.desktop`: the system default was right all along.
- **[observed]** shared-mime-info's `subclasses` lists the Office and EPUB types under
  `application/zip`, so `g_content_type_is_a(type, "application/zip")` is true for a .docx too.
  The rule has to name archive types exactly.

## What changed

- **fm-core** (`archive/mod.rs`):
  - `FOLDER_TYPES`: the plain archive types (zip, 7z, tar and its compressed forms, with the
    `x-gtar`/`x-zip-compressed` aliases), checked against the installed `freedesktop.org.xml`.
  - `browse_on_open(name_type, has_default_app)`: pure. Unknown type
    (`application/octet-stream` or empty) → folder; plain archive type → folder; any other type →
    launch, unless nothing opens it, then folder.
  - `opens_as_folder(path)` = `is_archive_file(path)` and `browse_on_open` on the type GIO guesses
    from the name alone (`name_content_type`), with `gio::AppInfo::default_for_type` for the app
    check. `opens_as_folder_with` takes the app check as a closure for tests.
- **fm-ui**:
  - `open_path` and `may_enter_archive` use `opens_as_folder` instead of `is_archive_file`.
  - `ItemInfo.browse_contents` (true for one selected file that is an archive by its bytes but
    doesn't open as a folder). The item menu adds **Browse Contents** (`nav.go` with the file's
    path) after Extract To…, not in an admin tab, the Trash or the picker, and not for plain
    archives or several files.
- Unchanged on purpose: Extract Here / Extract To…, Properties' archive section, typed or restored
  paths inside a file (`~/a.docx/word`), and searching inside an archive still use
  `is_archive_file`.

## Verified

- **[observed]** `scripts/check.sh` in the `rust-gtk.nix` shell: fmt, clippy `-D warnings`,
  tests (1439 passed, the tests on `headless.sh: private Broadway (pid 242547, :40)`), release
  build, `cargo deny` ("advisories ok, bans ok, licenses ok, sources ok"), "all checks passed".
- New tests: `archive::tests::only_plain_archive_types_open_as_folders`,
  `archive::tests::a_zip_based_document_launches_and_a_zip_is_entered` (a zip's bytes saved as
  .docx/.xlsx/.odt/.epub/.jar/.DOCX launch, `noext` and .zip/.tar.gz/.7z enter, `plain.zip` with
  text bytes doesn't), `fileops::menu::tests::a_zip_based_document_offers_browse_contents_and_a_zip_does_not`.
- **[observed] Live check** on a private Broadway display (:43), private bus, scratch `XDG_*`
  under `/tmp/gimbal-p2bq/live`, a fake default app for the .docx type (a script that writes its
  argument to `launched.txt`):
  - double-click `report.docx` → log `open: launched …/report.docx`, `launched.txt` holds the
    path, Files stayed in the folder;
  - double-click `test.zip` → inside it (`inside.txt`);
  - right-click `report.docx` → Open, Open With, Extract Here, Extract To…, **Browse Contents**,
    Rename… ; Browse Contents → `nav.go via Ui`, `Navigated … folder: …/report.docx`, showing
    `inside.txt`.
  - Afterwards `pgrep -x gtk4-broadwayd` printed nothing; app, display and bus stopped by PID.

## Kyle's hand check

Double-click a real .docx in Documents: it opens in Wordcraft. Right-click it: Browse Contents
is there.

## Released

**[observed]** Released as **Gimbal Files 0.3.1** on Dec 10, 2026 with P2bq, P2br and P2bs: tag
`v0.3.1` at a7bd08a (`scripts/check.sh` passed on it, 1467 tests), gimbal-nix main = stable =
89e54f4 ("What's new" section added), and Kyle's whole system built from it without switching
(`gimbal-files-0.3.1` in the closure). Not on any ISO. The hand checks above are still open.
