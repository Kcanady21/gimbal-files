# P2bi — archives, password-protected zip and 7z

Written 2026-11-29 against `main` at `6c368e9` (P2bh committed). No git command was run, the app
was not launched, and no pointer or keyboard input was injected.

## What was built

A password-protected zip (ZipCrypto or WinZip AES) and 7z (AES-256, with or without an encrypted
header) can now be read: listing, Extract, Copy out, Open, Open With and the P2bh export all use
a password the user typed in the window. Creating a password-protected archive is not in this
brief.

## New crates and features

`zip` gains `aes-crypto`; `sevenz-rust2` gains `aes256`. `zeroize` becomes a direct dependency of
fm-core. The `Cargo.toml` comment that said "Gimbal never decrypts (a later brief)" is replaced
with the reasons for the two features.

The new lock entries (all reachable only through those features; `cargo deny check` passes with
no new exception). *Corrected in Claude's review: the first draft listed `getrandom`, `wasi` and
the `windows-*` crates, which were already in the lock, and missed `cmov` and `ctutils`. This
list is `git diff Cargo.lock`'s added names.*

| Crate | Version | Licence |
|---|---|---|
| `aes` | 0.9.4 | MIT OR Apache-2.0 |
| `block-padding` | 0.4.2 | MIT OR Apache-2.0 |
| `cbc` | 0.2.1 | MIT OR Apache-2.0 |
| `cipher` | 0.5.2 | MIT OR Apache-2.0 |
| `cmov` | 0.5.4 | Apache-2.0 OR MIT |
| `cpubits` | 0.1.1 | MIT OR Apache-2.0 |
| `ctutils` | 0.4.7 | Apache-2.0 OR MIT |
| `hmac` | 0.13.0 | MIT OR Apache-2.0 |
| `inout` | 0.2.6 | MIT OR Apache-2.0 |
| `pbkdf2` | 0.13.0 | MIT OR Apache-2.0 |
| `sha1` | 0.11.0 | MIT OR Apache-2.0 |

All eleven are RustCrypto crates (`cmov` and `ctutils` are constant-time helpers from
`RustCrypto/utils`). `getrandom` 0.4.3, `sha2`, `zeroize` and the other helpers were already in
the lock. `zip`'s `zeroize` feature was not turned on: in zip 9.9.0 the key material is
cleared by unconditional `Zeroize` calls, and the feature is an empty marker that enables no
dependency and no extra clearing (`zip-9.9.0/Cargo.toml`, `read/aes.rs`).

## The password type

`fm_core::archive::Password` (`crates/fm-core/src/archive/password.rs`) wraps
`zeroize::Zeroizing<Vec<u8>>`:

- `Debug` prints exactly `Password(…)`; there is no `Display`, `Serialize`, `PartialEq` or
  comparison with a string.
- Dropping the last clone zeroes the bytes.
- `as_bytes` is for a format backend; `as_str` is used for 7z, whose crate wants UTF-16 text.

The leak test is
`fileops::tests::a_stored_password_extracts_without_entering_a_request_plan_or_report`. It runs a
real AES extract with the sentinel `sentinel-p2bi` in a child-free test process, then asserts the
sentinel appears in none of `Request`, `Plan`, `Report`, the report's lines, or the captured
`GIMBAL_LOG` lines. Under `cfg(test)` fm-core's `log_event` also appends every line to an
in-process buffer (`captured_log`), so the test does not depend on redirecting a child's stderr.

The password never enters a `Request`, `Plan`, `Report`, log line, summary, agent socket or job
status, the CLI, the undo stack, the session file or an error sentence.

## A1's API change and error mapping

`archive::list`, `read_entry`, `extract`, `extract_one` and all four `_from_index` forms now take
`&ReadOptions<'_>` in place of `&ArchiveLimits` (`ReadOptions` defaults to the default limits and
no password). `ReadOptions::with_password(limits, &password)` adds one. This replaced one
parameter with one parameter, so no function grew past clippy's argument limit, and every format
backend receives the same struct. A full options type was chosen over an extra parameter so the
limits and the secret travel together and a future read option does not touch nine signatures.

New errors on `ArchiveError`:

- `PasswordNeeded { archive }` → `"photos.zip is password-protected."`
- `WrongPassword { maybe_damaged }` → `"That password didn't work."`, or
  `"That password didn't work, or the archive is damaged."` for the weak-verifier formats.

The old `Encrypted { entry }` variant is gone; `Entry::encrypted` stays and still tells the UI
when to ask.

| Format | Listing | Reading without a password | A wrong password |
|---|---|---|---|
| zip AES | never needs one | `PasswordNeeded` from the backend's own encryption flag, before `by_index` | AES's verifier rejects it at once: `WrongPassword { maybe_damaged: false }` |
| zip ZipCrypto | never needs one | `PasswordNeeded` from the encryption flag | its one check byte usually rejects it; about 1 in 256 passes and then fails CRC/decode, mapped to `WrongPassword { maybe_damaged: true }` |
| 7z, plain names | works without one | the encrypted block's decoder returns `PasswordRequired` → `PasswordNeeded` | `MaybeBadPassword` or the decoder's CRC failure → `WrongPassword { maybe_damaged: true }` |
| 7z, encrypted names | `Archive::read` returns `PasswordRequired` → `PasswordNeeded` | the same | `MaybeBadPassword` → `WrongPassword { maybe_damaged: true }` |

ZipCrypto's false accept is mapped in two places: the zip backend maps a `Damaged` error from
`for_each`'s sink, and `extract_indexed` maps the sink error it saved before returning
`Cancelled` (the extraction sink deliberately stops the backend with `Cancelled`). Both paths
are covered by
`archive::tests::a_zipcrypto_false_accept_is_a_wrong_password_not_a_success`, which tries wrong
candidates until one passes the check byte, then asserts `WrongPassword` and no file. A1's
temp-and-rename means the failed entry leaves no target; the right password extracts.

7z passwords are converted through `SevenZPassword::from(&str)` (UTF-16 inside the crate). A
non-UTF-8 store entry is converted lossily, which cannot happen from the dialog.

## How the password reaches the worker

The UI process owns one `Arc<archive::PasswordStore>`, a `Mutex<HashMap<ArchiveKey, Password>>`
keyed by the archive's path, size and mtime (`ArchiveKey::for_path`). `Process` creates it and
`FileOps` passes the same `Arc` to the worker at spawn; the worker's `FileOperations` is built
with `with_password_store`. A job reads the password by archive key at plan **and** execute time.
Nothing is sent through the worker's `Start` message, so there is no ordering race with a
password message, and the password is not in a request, plan, event or report.

`FileOperations::plan_with(request, access)` and `execute_with(..., access)` take a
`PasswordAccess`:

- `Window` (the UI's own jobs) reads the store.
- `Automation` (a job carrying a `JobAuthorization`, i.e. the agent or the CLI) never reads it.

The UI's pre-job check (`Process::gate_archive_password`) uses the index's `encrypted` flags
through `ArchiveIndex::touches_encrypted` (a selected folder counts everything below it; an
empty selection is the whole archive). It asks **before** submitting an Extract, a Copy out, an
Open/Open With or a paste/drop. The planner repeats the check, so a missed pre-check still asks
before any file is written. `archive_cache.latest` supplies the index; a missing index simply
falls through to the plan's typed `password_need`.

The store is per process and never written to disk. A changed archive (different size or mtime)
has a different key and asks again; a restart has an empty store.

## Agents and the CLI

An agent or CLI request is planned and executed with `PasswordAccess::Automation`. Its
`PasswordNeeded` sentence gets `" Unlock it in the Gimbal window first."` appended in
`password_message`, even when the window has the archive unlocked. The worker does not open the
password dialog for a job that carries an authorization; it reports the refusal through the
ordinary agent path. `fileops::tests::an_automation_job_never_uses_a_stored_password` stores the
right password, plans with `Automation`, asserts the sentence and that the window's own plan
still succeeds.

## The prompt

`fileops::dialogs::prompt_password` builds a small modal `gtk::Window` (the archive's menu
colours via `gl-menu` / `gimbal-look`):

- title `"photos.zip is password-protected"`;
- `gtk::PasswordEntry` with `set_show_peek_icon(true)`;
- Unlock and Cancel; Enter activates Unlock, Escape cancels;
- after a wrong attempt it is reopened with `wrong = true`, showing
  `"That password didn't work."` and selecting the entry;
- `ui.begin_dialog()` / `end_dialog()` block hotkeys while it is open;
- Cancel calls `done(None)` and the caller shows the operation's normal cancellation line
  (`"Extraction cancelled."` / `"Opening cancelled."`); nothing is remembered.

Where it appears:

1. **Before an Extract** (Extract Here/To, a drop into a Gimbal folder, an archive paste) when
   the index says a selected entry or a descendant is encrypted and the archive is locked.
2. **Before a Copy out / Open / Open With**, the same way.
3. **When entering a 7z whose file names are encrypted**: `ArchiveLoadError::Password` from A2's
   listing opens the prompt. Unlock lists it; Cancel goes to the archive's parent folder.
4. **When a job still hits `PasswordNeeded` or `WrongPassword`** (a ZipCrypto false accept, a
   7z without a strong verifier, a changed archive): the plan's `password_need` or the report's
   `password_need` reopens it with the wrong-password line, and Unlock submits the same request
   again. A wrong stored password is forgotten first.
5. **P2bh export**: `ArchiveExport::new` asks at drag/copy start when the selection touches a
   locked encrypted entry. The provider is then private-type-only for that drag/copy, exactly
   as for the size cap; after Unlock the next drag or copy offers the file formats. Asking when
   the other application requests the bytes was rejected because there is no window to prompt
   in at that moment. This is the one place the live check needs two drags: GTK fixes a
   provider's formats when the drag starts and cannot reopen it.
6. **The preview pane never prompts**; its warning is still "This entry is password-protected."
7. **Properties** inside an archive now says
   `"Encrypted: you'll be asked for the password."`

Several passwords in one archive: the store holds one per archive, so the last password used
replaces the earlier one. A later entry with a different password gets the wrong-password
prompt; entering its password replaces the first. Going back to the first then asks again, which
is the documented limitation of the last-wins choice.

## Tests

New archive tests (all in `crates/fm-core/src/archive/tests.rs`, fixtures built by the crates
themselves):

- `an_aes_zip_needs_the_right_password` — no password refuses and writes nothing; right reads
  the bytes; wrong is `WrongPassword { maybe_damaged: false }` and leaves no file.
- `a_zipcrypto_false_accept_is_a_wrong_password_not_a_success` — finds a wrong password that
  passes the check byte, asserts `WrongPassword { maybe_damaged: true }` and no file, then the
  right password extracts.
- `a_7z_with_plain_names_lists_without_a_password` — list works, read needs the password, right
  reads, wrong is `WrongPassword`.
- `a_7z_with_encrypted_names_needs_a_password_to_list` — list without a password is
  `PasswordNeeded`, wrong is `WrongPassword`, right lists and reads.
- `an_encrypted_entry_is_touched_through_its_folder` — the selection helper counts descendants
  and the whole archive.
- `a_changed_file_asks_again`, `debug_never_prints_the_password` and `a_missing_file_has_no_key`
  in `archive/password.rs`.
- fileops: the leak test, the no-password plan refusal, and the automation refusal.
- fm-ui pure tests: `locked_selection` from the index flags, the archive title and the
  first/retry state, and the existing key/mtime cache test.

`PATH="$HOME/.rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin:$PATH" scripts/check.sh`
printed `all checks passed`: 1352 passed, 0 failed, 40 ignored across the workspace (fm-core
661, fm-ui 622, plus the fm-agent/fm-cli suites), with format, clippy `-D warnings`, the release
build and `cargo deny check` all clean.

## Live checks

Not run in this session: the brief forbids pointer/keyboard injection and launching Kyle's
Gimbal, and the machine already has one running. For the live run:

1. Double-click `secret.txt` in an AES zip: the prompt appears. A wrong password shows the line;
   the right one opens the file. Open it again: no prompt.
2. Extract Here on the same zip: no prompt (already unlocked), files land.
3. A ZipCrypto zip: Extract Here prompts, then works.
4. A 7z with encrypted names: entering it prompts. Cancel goes back; Unlock lists it.
5. Drag an encrypted entry to Zen: the prompt appears at drag start. Unlock, then drag again;
   Zen gets the file (the first drag is private-type-only by GTK's design).
6. Quit and restart Gimbal: the same archive asks again.
7. The CLI extracting the AES zip while the window has it unlocked: refused, with
   "Unlock it in the Gimbal window first."

## Files changed beyond the brief's Output list

- `crates/fm-core/Cargo.toml` — the `zeroize` dependency (the brief's Output says `Cargo.toml`,
  which is also the workspace manifest).
- `crates/fm-ui/src/fileops/worker.rs` — the worker is the only place that knows whether a job
  carries an `agent::JobAuthorization`; it picks `PasswordAccess::Automation` for those and
  threads the same access into `execute_with`, and it sends the plan's `password_need` on a
  refusal.
- `crates/fm-ui/src/fileops/progress.rs` — its test-only `Report` literals gained
  `password_need: None` for the new field.

No other file changed.
## Claude's review (Nov 29)

**Verdict: approved, no code changes (one notes correction), pending Kyle's live run.**

Gates [observed]: `scripts/check.sh` with 1.95.0 passes, **1352 passed, 0 failed, 40 ignored**
(matches).

Read against the brief [read]:
- **Dependencies:** exactly the two approved features, plus `zeroize` direct. The notes'
  table was wrong, and I corrected it above: 11 crates were added, all RustCrypto MIT/Apache.
  `getrandom`, `wasi` and `windows-*` were already in the lock. `cargo deny` is clean.
- **`Password`:** `Zeroizing<Vec<u8>>`, a `Debug` of `Password(…)`, no `Display`, `PartialEq`
  or serialisation. `PasswordStore` has no `Debug` at all. `password_need` on plans and reports
  is only `Needed` or `Wrong`. The leak test covers request, plan, report, report lines and the
  captured log.
- **The worker path:** a shared `Arc<PasswordStore>` is read at plan and execute time by
  archive key, with no password in any message. Automation (an authorized agent or CLI job) never
  reads the store, and that is tested.
- **Remaining copies, accepted as limits:** the dialog copies `PasswordEntry::text()` into a
  `GString` that isn't zeroized (GTK's own entry buffer is secure memory), and sevenz-rust2
  builds its own UTF-16 `Password` that isn't zeroized. Both live in the UI process only, for
  the length of one call.

Headless check [observed], with a scratch harness linked to fm-core and archives made outside
the agent's tests:
- An **Info-ZIP `zip -P` (ZipCrypto)** zip: list works and flags the entry as encrypted. No
  password gives `"…" is password-protected.` Six wrong guesses each give "That password didn't
  work." The right one returns the bytes.
- An **AES-256 zip**: the same three answers.
- A **7z with encrypted names and AES on LZMA2** (7-Zip's own chain; the agent's fixtures used
  AES alone): listing needs the password, a wrong one gives "…or the archive is damaged", and
  the right one reads.

Live run: `/tmp/gimbal-p2bi/run.sh`, with fixtures and passwords in `/tmp/gimbal-p2bi/ext`. It
covers the prompt with wrong and right passwords, no second prompt, ZipCrypto, a 7z with hidden
names (Cancel and Unlock), the Properties sentence, the CLI refusal while unlocked, a restart
asking again, and the drag-start prompt for Zen. At the end it greps logs, config and state for
the three passwords.

### Kyle's live run (Nov 29) and the prompt fix

Every check passed except one: **the password prompt could lose focus to the main window**
when the pointer was over the window's background. It then wouldn't take input, and Gimbal could
only be closed from a terminal or a shortcut.

Cause [read]: the prompt was a modal `gtk::Window` (`transient_for` the main window). With
Mango's focus-follows-mouse, the pointer over the main window gave it the keyboard. The main
window ignores input while a modal is open, and the prompt could sit behind it.

Fix: `prompt_password` is now a popover on the main window's root widget, centred in its top
third, built like the Rename and Compress forms (`gl-menu` rows, `popup::show_named`,
`begin_dialog` / `end_dialog` and `set_editing`). A popover belongs to the main window's surface
and holds the keyboard while open. Escape and a click outside both close it as Cancel, once,
through `closed`. I chose this over `adw::AlertDialog`: libadwaita only draws a dialog inside
an `AdwWindow` / `AdwApplicationWindow`. In the "Desktop's title bar" mode the main window is a
plain `gtk::ApplicationWindow`, and `adw_dialog_present` falls back to `present_as_window`
(`libadwaita-1.9.1/src/adw-dialog.c:2087`), which is the same separate window. The fix also drops
the old window's fixed 360 px width and 18 px margins, which broke CLAUDE.md's look rules.

Gates [observed]: **1352 passed, 0 failed, 40 ignored.** Re-check: `/tmp/gimbal-p2bi/recheck.sh`
(hovering in both title-bar modes, Escape and click-outside as Cancel, a retry, the 7z, and the
drag-start prompt).

### Kyle's re-check (Nov 30): the cut-off prompt and the heading hover

Everything passed except two things on the popover prompt, under Gimbal's own title bar:

1. **The prompt was cut off on the right**, with Cancel and Unlock out of sight. Cause [read,
   observed]: the popover hung off `window.child()`. On an `AdwApplicationWindow` that is
   libadwaita's `AdwDialogHost`, whose `size_allocate` gives *every* child the whole window's
   size and never calls `gtk_popover_present` (`libadwaita-1.9.1/src/adw-dialog-host.c:341`).
   After the next window allocation the popover was laid out window-wide inside its small
   surface. A temporary probe measured it: 1257 px wide in a 390 px surface, the buttons at
   x = 985. Under the desktop's title bar `window.child()` is Gimbal's own box, whose layout
   manager presents popovers (`gtk-4.22.4/gtk/gtklayoutmanager.c:363`), which is why only one
   mode showed it. Fix: `prompt_anchor` uses the `AdwApplicationWindow`'s content box (the same
   root `gtk::Box` as the other mode). Regression test
   `real_prompt_popover_keeps_its_size_after_a_reallocation` (real GTK, own process, scratch
   `XDG_*`) checks both window types. It fails on the old anchor ("laid out 1257 wide (natural
   232)") and passes on the new one [observed].
2. **The title lit up on hover like a button.** It used the `gl-menu-item` class for its size and
   padding. So does every Settings section heading (Sort, View, Window, Updates and others), which
   had the same hover. `look/css.rs` now adds `label.gl-menu-item:hover { background-color:
   transparent; }` after the row hover, so labels never light up. Buttons are unaffected, since
   their own node is a `button`. Test: `menu_headings_do_not_light_up_like_rows`.

Not a bug: "Settings never asked to reopen windows." P2bb's design is the note "Changes apply
to new windows." plus a **Reopen windows** row, with no question asked. My recheck script
described it wrongly.

Gates [observed]: **1354 passed, 0 failed, 41 ignored**, `cargo deny` ok.
