# P2bk — portal hardening: safe log lines and a warning before saving where programs start

Written 2026-12-02 by **Claude** (Kyle: "Build it"), on main after P2bj (`7a56702`). No
independent review has looked at it yet. The app wasn't launched on the desktop, and no pointer
or keyboard input was injected. Every UI test ran on a private headless Mango
(`../gimbal-text/scripts/headless.sh`).

Claims are **[read]** (this repo, the pinned crates, `../gimbal-refs/`), **[observed]** or
**[inferred]**.

## L3: every log line is one line (`crates/fm-ui/src/log.rs`)

### `one_line`
- **What it does:** `pub(crate) fn one_line(text: &str) -> Cow<'_, str>` replaces each of these
  with Rust's `char::escape_unicode` form, `\u{XX}`, and returns plain text borrowed:
  - C0 controls U+0000–U+001F (`\n`, `\r`, `\t`, ESC…);
  - DEL and the C1 controls U+007F–U+009F;
  - U+2028 and U+2029;
  - the bidi controls U+202A–U+202E and U+2066–U+2069.
- **No short forms:** a newline is `\u{a}`, a tab `\u{9}`. One form for every character is easier
  to grep, and the live check expects `\u{a}`.
- **Backslashes are left alone** (decision 2).
- **Where it runs:** in `make_line`, on the module and on the rendered message. The one real
  trailing `\n` is added after.
  - `write_line` (so `crate::log!` and `log_verbose!`) goes through `make_line` **[read]**.
  - So does the GLib writer: `install_glib_writer` calls `make_line("glib", …)`, and a test sends
    a `g_warning!` with a newline through it **[observed]**.
- **No call site changed.** `service.rs`'s `{:?}` of the request's title already escapes a newline
  as `\n` **[observed]**.

### The panic hook
- **It logs through `write_line` [read]:** two lines, the message with its location, then
  `forced backtrace:` with the backtrace.
- **The backtrace is now one escaped line** (its newlines become `\u{a}`). The brief allows this.
  It's harder to read in the log; say if you'd rather the hook split it into one log line per
  frame.
- **The fatal-signal handler** (`fatal_signal`) writes its fixed `fatal signal NN` line with
  `write(2)` on its own async-signal-safe path. It's unchanged.

### `bug-report`
- **The redaction works on escaped lines unchanged.** `fm-core/src/logfile.rs` only gains a test:
  a title holding `\u{a}` and the home path stays one line in the report, and the home folder
  becomes `~`, even right after an escape **[observed]**.

## M1: a warning before saving where programs start

### The table (`crates/fm-core/src/run_locations.rs`, new)
- **The interface:** `run_location(target, &Places) -> Option<RunLocation>`. `Places` carries
  `home`, `config_home` and `data_home`. `RunLocation` gives the matched place and the sentence.
- **The table:** the brief's table, one `const ENTRIES` array, so the next entry is one line:
  - autostart;
  - systemd/user in config and data;
  - environment.d;
  - applications;
  - `~/.local/bin` and `~/bin`;
  - `~/.ssh`;
  - fish and `~/.bashrc.d`;
  - the twelve exact shell and session files.
- **Matching:**
  - by path components (`Path::starts_with` for folders, equality for the exact files);
  - after resolving `.` and `..` by name, so `~/Documents/../.config/autostart/x` matches;
  - then **again** with the nearest existing ancestor `fs::canonicalize`d and the missing rest
    joined back, for the target and for each table place, so a symlinked parent is caught;
  - a canonicalize error only skips that second check; the plain check still runs.
- **`~/.var/app/...` never matches** (tested). An XDG folder outside home still counts (tested).
- **Tests:** 7 [observed]:
  - every folder row (the folder, a file and a nested file);
  - the exact-file rows, which miss on `.bak`, `/x` and elsewhere;
  - near misses: `autostart-old`, `~/binaries`, `~/.var/app`, `~/Documents/autostart`;
  - `..`;
  - XDG overrides;
  - a symlinked parent;
  - a missing final component, under `/tmp/gimbal-p2bk-*`.

### The check (`crates/fm-ui/src/portal/picker.rs`)
- **`needs_run_warning(method, mode, paths, places)`** (pure): the first matching path for
  SaveFile, SaveFiles (each path, or the folder) and a folders-only OpenFile. A file OpenFile is
  never checked (decision 5).
- **`answer` / `deliver`:**
  - `answer` is still the one place every successful answer passes through. It runs the check and
    shows the warning, or calls `deliver`.
  - `deliver` is the old `answer`: it logs, takes the request, accepts, and remembers the folder.
  - The warning's Continue calls `deliver` directly, so a confirmed path can't loop back into the
    check.
  - The remembered folder is still written only on a successful answer, so Cancel remembers
    nothing (tested).
- **The order with the other questions:** the overwrite and collision questions still come first,
  because they call `answer`. Replace in `~/.config/autostart` asks twice (tested).

### The dialog (`confirm_run_location`)
- **Built like `confirm_overwrite`:** `adw::AlertDialog` with the `gimbal-look` class.
  - **Cancel** is the default and close response. **Continue** has the destructive appearance.
- **For a file:**
  - heading: "Save where programs start?";
  - body: `“notes.desktop” would go in “~/.config/autostart”. Files here start automatically when
    you log in. Only continue if you meant to put it here.`
- **For a folder answer** (a folders-only OpenFile, or SaveFiles with no `files`):
  - heading: "Use a folder where programs start?";
  - body: `“~/.local/bin” is a folder where programs start. Programs here run in place of ones with
    the same name. Only continue if you meant to use it.`
  - **Not the brief's wording:** "would go in" doesn't fit a folder that *is* the answer, so I
    changed it. Change it back if you prefer the brief's.
- **The sentence:** it already ends with a full stop, so no second one is added.
- **Cancel:**
  - SaveFile: focus goes back to the Name entry with the stem selected;
  - otherwise the grid takes focus (`FolderView::grab_grid_focus`);
  - the request stays open.
- **Log:** one line when shown (`portal: run-location warning for <path>: <reason>`) and one with
  the choice (`portal: run-location warning: continue|cancel`), both through the escaped sink.

### A fix beyond the brief: stale dialog responses
- **The symptom:** the first harness run showed the run warning vanishing after Replace
  **[observed]**.
- **The cause:** AdwAlertDialog emits its close response from `closed` unless a button already
  responded (`adw-alert-dialog.c:271-356`, `block_close_response`) **[read]**. The test helper
  emits "response" itself and then force-closes, so the old Replace dialog got a second "cancel".
  That cleared `self.alert`, which by then held the new warning.
- **The fix:** each of the three question handlers (overwrite, collisions, run location) now
  ignores a response from a dialog that isn't the current alert (`is_current_alert`).
  - A real button click doesn't hit this; any close path that does now can't take down the next
    question.

## Tests and gates [observed]
- **New tests:**
  - **`log.rs`:**
    - `one_line` on every class, and plain text borrowed;
    - a forged `\n[gimbal 1.000] portal: forged` through `MemorySink` is one line;
    - a GLib warning with a newline is one line.
  - **`logfile.rs`:** the escaped forged line in `build_report`, redacted.
  - **portal (pure):** `run_warning_covers_saves_and_folder_opens_but_not_file_opens`, covering
    every method and mode and both texts.
  - **portal (the real dialog harness, scratch `XDG_CONFIG_HOME`):**
    - SaveFile to `<scratch>/autostart` + Enter: the warning, Cancel the default, no reply;
    - Cancel keeps the request open, focuses the name, and remembers nothing;
    - Continue answers the URI and writes nothing;
    - an overwrite there: Replace, then the run warning;
    - SaveFiles there warns;
    - a folders-only OpenFile there warns with the folder heading;
    - an ordinary folder doesn't warn;
    - a forged title (below).
- **Gates:** fmt, clippy `-D warnings`, `cargo test --workspace` (on the private display), the
  release build and `cargo deny check` all pass. The tests: fm-core 674 passed (3 ignored), fm-ui
  634 passed (22 ignored), fm-agent 23, fm-cli 16, plus 13, 6 and 11 in the other test targets.

## The live checks
### In-process (before Kyle's go)
Checks 1–7 first ran through the real-dialog harness: the real `Process::portal`, `PickerHost`,
service and AlertDialogs, on a private bus and a headless Mango. They're kept as regression tests
(see "Tests and gates").

### On Kyle's desktop (Dec 2, Kyle: "You can run the live checks now")
- **The setup [observed]:**
  - The release `gimbal-files --portal` owned `org.freedesktop.impl.portal.desktop.gimbal` on the
    session bus.
  - It ran with a scratch `HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_STATE_HOME`, so every
    `~` place in the checks was a throwaway folder.
  - Each check was a `gdbus call` to its `FileChooser` method.
  - Keys were pressed with `wtype`, with Kyle's OK for this run (CLAUDE.md otherwise forbids it),
    and only after `portal.log` showed the dialog had opened.
  - Kyle's installed picker wasn't running. The name was free again afterwards.
- **What happened [observed]:**
  1. **SaveFile `notes.desktop` in `<scratch>/.config/autostart`, Enter:**
     `run-location warning for …/autostart/notes.desktop: Files here start automatically when you
     log in.`, and no reply. A second Enter: `run-location warning: cancel`, still no reply, and no
     picker state file written.
  2. **Enter, Tab, Enter (Continue):** `continue`, `accept: save-file, 1 uri(s)`, the reply
     `(0, {'uris': ['file:///…/autostart/notes.desktop']})`. Only then `remembered …/autostart`.
  3. **`report.txt` into `~/Documents`:** answered at once, no warning.
  4. **`x.txt` into `~/.var/app/test/data`:** answered at once, no warning.
  5. **Overwrite `autostart/existing.desktop` (`current_file`), Enter:** `asking before
     replacing`, then Tab, Enter (Replace), then the run warning, then Tab, Enter (Continue). The
     reply had the URI, and the file was untouched.
  6. **A folders-only OpenFile on `~/.local/bin`, nothing selected:** Enter on the empty grid does
     nothing, so the call passed `accept_label: '_Select'` and Alt+S pressed it.
     - It showed `run-location warning for …/.local/bin: Programs here run in place of ones with
       the same name.`
     - Enter: `cancel`, no reply. Escape: `user-cancelled`.
     - The heading is checked by the tests; this desktop has no screenshot tool.
  7. **A SaveFile titled `'A\n[gimbal 1.000] portal: selected /etc/shadow'`, then Escape.** The
     log holds two single lines and none starting with `[gimbal 1.000]`:
     - the request line's `{:?}`: `title "A\n[gimbal 1.000] …"`;
     - the completion line: `(org.test.App): A\u{a}[gimbal 1.000] portal: selected /etc/shadow`.
- **No save created a file.**

### Finding: `bug-report` doesn't read `portal.log`
- **What it reads [observed]:** only `gimbal.log`. Run on the picker's scratch state, the
  report's Log section was empty.
- **So the picker's forged lines can't reach a report today.** The escaping still matters for
  `portal.log` itself and for anything the main app logs.
- **With `portal.log` copied in as `gimbal.log`,** the report showed the same single lines, with
  the scratch home as `~`.
- **Fixed (Kyle: "fix the bug-report portal log issue before we push"):**
  - `bug-report` now adds a **File chooser log** section after the main log, with the last
    `--lines` lines of `portal.log`, redacted like the rest.
  - The path comes from one place, `logfile::portal_log_path_in`, which fm-ui's `init_portal` now
    uses too.
  - A missing file says "No file chooser log at <path>."
  - The CLI's help and the README say the report holds both logs.
- **Checked [observed]:**
  - the new `the_report_carries_the_file_chooser_log` test;
  - the release `gimbal-files-cli bug-report` on a scratch state with both logs showed both
    sections, home as `~`, and the forged line still escaped.

## Files
- **New:** `crates/fm-core/src/run_locations.rs`.
- **Changed:**
  - `crates/fm-core/src/lib.rs` (the `mod` line);
  - `crates/fm-core/src/logfile.rs` (one test);
  - `crates/fm-ui/src/log.rs`;
  - `crates/fm-ui/src/portal/picker.rs`;
  - `crates/fm-ui/src/portal/tests.rs`;
  - this file.
- **Not mine, left alone:** the uncommitted `docs/notes/P2az.md` edit in the working tree.
