# P2ay — archives A1: the archive core in `fm-core`

Run 2, written 2026-11-29. Started from the run-1 handoff
(`P2ay-archives-a1-core-HANDOFF-run1.md`) and the brief `P2ay-archives-a1-core.md`;
scope from `../scoping/archives.md`. Nothing here is committed; no git command was run [observed:
no git commands in this session].

A1 is a GTK-free `fm-core` module. There is no UI change and nothing to check in a live
session; A2 is the first brief that needs one.

## What was built

`crates/fm-core/src/archive/` now compiles and is exported by `pub mod archive;` in
`lib.rs` (run 1 left the line commented out).

| File | Lines | What it holds |
|---|---:|---|
| `mod.rs` | 394 | Public types: `ArchiveKind`, `Entry`, `ArchiveIndex`, `ArchiveLimits`, `ArchiveError`, `Progress`; `list` and `read_entry`. Run 1's spec, with the unused `subject` helper and a broken doc link removed. |
| `detect.rs` | 305 | `ArchiveKind::detect/extension/label/can_create` (run 1, two compile bugs fixed). |
| `path.rs` | 183 | `place`, `display_name`, `parent`, `ancestors`; unsafe-name rules (run 1, one test fixed). |
| `index.rs` | 279 | `RawEntry`, `ArchiveIndex::build/kind/children/entry`. Groups children by folder and synthesises missing parents. |
| `limit.rs` | 176 | `Budget` (entry ratio, total bytes/ratio) and `check_count`. |
| `source.rs` | 418 | Format trait, `open/kind_of/format_for`, `Want`, `CancelReader`, `drain`, `Pump`, `Reporter`, `CountingReader`. |
| `zipfmt.rs` | 327 | zip read, list, create. |
| `tarfmt.rs` | 272 | tar, tar.gz, tar.bz2, tar.xz, tar.zst read and list; tar.gz/tar.xz create. |
| `sevenzfmt.rs` | 306 | 7z read, list, create. |
| `extract.rs` | 572 | Selection, conflict policies, safety checks, atomic writes, folder times. |
| `create.rs` | 365 | Source walk, `CreateOptions`, atomic destination, `free_archive_name`. |
| `tests.rs` | 815 | 21 end-to-end tests plus three embedded fixtures. |
| `fixtures/` | 465 B | `tar_bz2.bin`, `tar_zst.bin`, `enc.zip`. |

Run 1's three files could never have compiled: `detect.rs` parsed the tar checksum as decimal
instead of octal, used `\xBZ` (not a hex escape) and `path.rs` had a `\u{...}` escape inside a byte
string. Two test-side borrow errors and a missing `Default for ArchiveLimits` also surfaced
[observed: `cargo check`]. All are fixed; the checksum is now `u64::from_str_radix(text, 8)`.

## Crates

Added to `[workspace.dependencies]`, pinned `=x.y.z`, used only by `fm-core` [read: the two
`Cargo.toml`s]. `cargo tree -p fm-core -e normal` shows the direct set below and the transitive
additions `miniz_oxide 0.9.1`, `adler2 2.0.1`, `simd-adler32 0.3.10`, `crc32fast 1.5.6`,
`filetime 0.2.30`, `typed-path 0.13.0`, `constant_time_eq 0.6.2`, `zeroize 1.9.1`, `sha2 0.11.2`,
`indexmap 2.14.2`, `memchr 2.8.3`, `tinyvec 1.13.3` [observed].

| Crate | Version | Licence | Features | Why |
|---|---|---|---|---|
| `zip` | 9.9.0 | MIT | `deflate-flate2` | zip read and write |
| `tar` | 0.4.46 | MIT OR Apache-2.0 | none | tar read and write; `xattr` off |
| `flate2` | 1.1.11 | MIT OR Apache-2.0 | `rust_backend` | deflate for zip; gzip for tar.gz |
| `lzma-rust2` | 0.26.0 | Apache-2.0 | `std`, `xz`, `encoder` | xz read/write; also 7z's LZMA |
| `bzip2-rs` | 0.1.2 | MIT OR Apache-2.0 | none | tar.bz2 decode only |
| `ruzstd` | 0.9.1 | MIT | `std` | tar.zst decode only |
| `sevenz-rust2` | 0.27.0 | Apache-2.0 | `compress` | 7z read and write |

Every licence and transitive licence is already allowed by `deny.toml`; the file was not
touched [observed: `cargo deny check` → `advisories ok, bans ok, licenses ok, sources ok`].

Feature notes [read in each crate's source]:

- `zip`'s own `deflate` feature pulls `deflate-zopfli` and `deflate-flate2-zlib-rs`; only
  `deflate-flate2` is on, plus our own `flate2/rust_backend`.
- `zip/time` stays off: the modification time is parsed without it; `DateTime`'s getters are
  public.
- `sevenz-rust2`'s defaults (`aes256`, `bzip2`, `compress`, `ppmd`, `util`) are trimmed to
  `compress`. `bzip2` would bring a C library; `aes256` is unused because Gimbal never decrypts.
- `lzma-rust2/lzip` and `optimization` are off in our own line, but `sevenz-rust2` switches
  `optimization` on itself (`Cargo.toml` of 0.27.0). That feature contains handwritten x86-64 and
  aarch64 assembly in `range_dec.rs` and `lz/` [read]. The tree is pure Rust with no C library,
  but it is **not** `unsafe`-free. `fm-core`'s own `#![forbid(unsafe_code)]` is untouched.
- `bzip2-rs` is frozen (last release 0.1.2, February 2021) but is `forbid(unsafe_code)`,
  decode-only, and no advisory is raised. The maintained `bzip2` 0.6.1 defaults to
  `libbz2-rs-sys`, whose `bzip2-1.0.6` licence is not in `deny.toml`; switching would need Kyle's
  approval to widen the list.

## Public API

`list`, `read_entry`, `extract`, `create` all block and only call back through `cancel` and
`progress`, so a UI runs them on a worker.

```rust
use fm_core::archive::*;

let limits = ArchiveLimits::default();
let cancel = || false;
let index = list(&path, &limits, &cancel)?;            // table of contents
let root = index.children("");                          // direct children of the archive
let deep = index.children("docs/2024");                 // O(children), never a scan
let entry = index.entry(std::path::Path::new("a.txt"));

read_entry(&path, "a.txt", &mut sink, &limits, &cancel)?; // one file's bytes

extract(
    &path,
    &[std::ffi::OsString::from("docs")],                // "" or &[] means the whole archive
    &target_dir,
    ConflictPolicy::KeepBoth,                           // Skip | Replace | KeepBoth | Ask(..)
    &limits,
    &cancel,
    &mut |progress: Progress| { /* at most 4 times a second */ },
)?;

create(
    ArchiveKind::Zip,                                    // SevenZ | TarGz | TarXz elsewhere
    &[selected_file, selected_folder],
    &base_dir,
    &dest,                                               // must not exist
    CreateOptions { level: CompressionLevel::Default },
    &cancel,
    &mut |progress| {},
)?;

let free = free_archive_name(dir, "Archive", ArchiveKind::Zip); // Archive (2).zip, ...
```

`ExtractReport.items` holds one `ItemOutcome` per entry: `Extracted(PathBuf)`,
`Skipped(SkipReason)` (`AlreadyExists`, `Symlink`, `SpecialFile`) or
`Refused(ArchiveError)` (unsafe, encrypted, unsupported). Only a limit, a cancel, a damaged entry
or an I/O failure returns `Err`; files finished before it stay.

`CreateReport` gives `path`, `entries`, `bytes` and the `skipped` sources (`SkippedSource`).
`free_archive_name` counts a dangling symlink as taken.

`ArchiveKind::detect(path, first_bytes)` uses magic first and the name only to refine
`tar.gz`/`tgz`, `tar.bz2`/`tbz2`/`tbz`, `tar.xz`/`txz` and `tar.zst`/`tzst`; a `.zip` that is not
zip is `None`.

## Safety rules, as implemented

- **Names.** `path::place` refuses an absolute name, any `..` component (even `a/../b`), an empty
  name, a NUL, and — for zip/7z names — a leading drive letter and `\` as a separator. Refused
  entries stay in the index under their raw name, as root children with `unsafe_path` set;
  `extract` reports them as `Refused`, `read_entry` returns `UnsafeEntry`.
- **On-disk symlinks.** Before creating anything under `target_dir/a/b`, every component below
  `target_dir` is `symlink_metadata`d; a symlink there refuses that entry (`UnsafeEntry`). The
  check is cached per component. This catches a user's link and one left by another tool, not only
  names inside the archive.
- **No links or special files are ever created.** Symlink, hard-link, device and FIFO entries are
  listed and skipped. Extraction never follows an archive symlink.
- **Atomic file writes.** Each file is written to `.<name>.gimbal-extract-<pid>-<n>` in its
  folder, given its mode and time, then placed. `Replace` uses `rename` (atomic overwrite);
  `Skip` and `KeepBoth` use `hard_link`, which refuses to overwrite, then remove the temp. A
  cancel, a limit or an error removes the temp.
- **Modes.** Files get `(0o644 | (archive mode & 0o111)) & !umask`; setuid, setgid and sticky are
  never set (zip's reader clears them too). Folders are created with the default and their times
  are set last, deepest first.
- **Create never overwrites.** The archive is written to
  `.<dest name>.gimbal-part-<pid>-<nanos>-<n>` in the destination folder, then `hard_link`ed to
  `dest` and the temp removed. An existing `dest` is refused up front and again by the link.
- **Create's walk** uses `symlink_metadata` only, stays on the base folder's device, never opens a
  FIFO or device, sorts each folder and the final entry list, and refuses a source outside
  `base_dir` (`NotInsideBase`). Through a symlinked parent it refuses too, because the parent is
  canonicalised before the inside check.

## Limits and their defaults

`ArchiveLimits::default()` [read: `mod.rs`]:

| Field | Default | Why |
|---|---:|---|
| `max_entries` | 250,000 | A Linux kernel tree is about 80,000 files; an index entry is a few hundred bytes, so this caps the index near 75 MB. |
| `max_total_bytes` | 64 GiB | Larger than any plausible single desktop extraction; stops an infinite stream. |
| `max_entry_ratio` | 100 | Applies where a per-entry packed size exists (zip). A deflate entry cannot exceed about 1032×, so a bomb still passes 1000 but is caught at 100. |
| `max_total_ratio` | 100 | For tar and 7z, where per-entry packed sizes don't exist, the whole archive's size is the guard. |

The ceiling is `min(max_total_bytes, max_total_ratio × archive file size)` [read: `limit.rs`].
`check_entry` also refuses an entry whose declared size alone exceeds the ceiling; `admit`
pre-checks declared sizes; `charge` counts bytes as they arrive, so a lying header still stops.
Bytes decoded only to pass over an unwanted tar/7z entry are not charged: re-extracting a folder
whose files are all skipped must not hit the unpack limit. They cost time only, and the drain loop
checks cancel.

A legitimate file that compresses beyond 100× (a zero-filled image, a solid 7z backup) is refused
with a message naming the limit; `ArchiveLimits` exists for a later "extract anyway".

## What each format supports or refuses

| Format | Read | Create | Notes |
|---|---|---|---|
| zip | yes | yes (default) | deflate; stored for folders and symlinks; DOS time read and written as UTC, 2-second resolution |
| tar | yes | no | regular, folder, symlink; hard links and devices listed, skipped |
| tar.gz | yes | yes | `MultiGzDecoder` reads concatenated streams |
| tar.bz2 | yes | no | decode only (`bzip2-rs`) |
| tar.xz | yes | yes | `lzma-rust2`, presets 3/6/9 |
| tar.zst | yes | no | decode only (`ruzstd`) |
| 7z | yes | yes | COPY/LZMA/LZMA2/BCJ/DELTA decode; PPMd, Brotli, BZip2, Deflate, LZ4, Zstd are marked `unsupported` per entry because their features are off |
| rar | no | no | not in this module |

- **Encrypted.** Zip entries are flagged from the central directory; a password is never asked
  for. 7z content encryption is visible from the AES coder ID (`is_file_encrypted`), and is
  refused per entry. A 7z archive with an **encrypted header** cannot be listed at all: reading
  the header fails before names exist, and `list` returns `Encrypted { entry: "" }` ("This archive
  is password-protected").
- **7z symlinks** are not stored on create: the crate's `ArchiveEntry::from_path` follows links
  and has no symlink concept. `create` reports them in `skipped` with that reason. On read, 7z has
  no link type, so links appear as files.
- **7z names** are UTF-16 in the format; a non-UTF-8 Linux name is written through
  `to_string_lossy`. Tar and zip keep raw bytes.
- **Zip symlinks** store the target as the entry's data (what the crate and unzip expect).
  Listing a zip therefore decompresses each symlink target, capped at 4 KiB.
- **Tar listing** necessarily decodes the stream up to the last header; each entry is drained
  through the cancel check.
- **Damaged entries.** A short or over-long entry, a bad checksum or a decode error stops the run
  with `Damaged { entry, reason }`; the entry in progress is removed. Unsafe, encrypted,
  unsupported, symlink and special entries are recorded per entry and the run continues.

## Tests

Run with `PATH="$T:$PATH" cargo test -p fm-core --lib archive::` from `$PROJ`; 38 passed, 0
failed [observed]. The 21 end-to-end tests create and remove their own
`/tmp/gimbal-p2ay-<test>-<pid>-<nanos>` folders.

- round trips for create→list→extract: zip, 7z, tar.gz, tar.xz;
- read and list: tar, tar.gz, tar.bz2, tar.xz, tar.zst;
- names with spaces, Unicode, a newline and non-UTF-8 bytes (tar);
- zip slip: `../evil`, `/abs`, `link -> /etc`, `chain -> ../../../../etc/passwd`; all refused or
  skipped, nothing outside the target; `read_entry` on `../evil` is `UnsafeEntry`;
- zip bomb: a 16 MiB zero file deflated under 1 MiB trips the 100× ratio and leaves the target
  empty;
- encrypted zip fixture: listed with `encrypted`, refused on extract and on `read_entry`;
- missing parents synthesised; a reference scan checks every parent exists and each folder's
  direct children;
- cancel mid-extract (after the index, inside the file) and mid-create (after the temp exists):
  `Cancelled`, no partial file, no temp;
- all three conflict policies, `Ask` choosing `KeepBoth`, and `Ask` returning `Cancel`;
- entry limit; named-folder extraction only; a symlink already in the target refuses the entry;
  executable bit kept and setuid dropped; `free_archive_name` counting a dangling symlink;
- zip and tar symlink round trips; 7z create reports symlinks as skipped.

The 17 unit tests in `detect`, `path`, `index` and `limit` are run by the same filter.

### Gates [observed]

From `$PROJ` with `T="$HOME/.rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin"` and
`PATH="$T:$PATH"`:

- `cargo fmt --all --check` — clean;
- `cargo clippy --workspace --all-targets -- -D warnings` — clean;
- `cargo test --workspace` — fm-core 599 passed, 0 failed, 1 ignored; the whole workspace
  1247 passed, 0 failed, 31 ignored;
- `cargo build --workspace --release` — finished;
- `cargo deny check` — `advisories ok, bans ok, licenses ok, sources ok`.

`scripts/check.sh` was then run once from `$PROJ` with the same `PATH` and printed
`all checks passed` [observed]. Its tests step is the source of the counts above.

## Decisions and things Claude should confirm

1. **Stricter drive letters.** Run 1's `path.rs` test expected `a:c/b.txt` to be safe under
   Windows-like rules while `c:notes.txt` was unsafe; those cannot both hold under a
   "leading drive letter" rule. Gimbal now treats any leading `X:` as unsafe, so `a:c/b.txt` is
   refused too. `a/c:d.txt` stays safe.
2. **Zip `Replace`** uses `rename`, so it atomically replaces a file or symlink; it refuses to
   replace a directory (`Skipped(AlreadyExists)`). A3 can trash conflicting targets before
   calling `extract` if it wants a directory conflict to win.
3. **`KeepBoth` naming** is a private copy of fileops' `name (copy).ext` / `name (copy 2).ext`,
   because `copy_name` and `free_copy_name` are private in `fileops/mod.rs:322-362`. Making those
   two `pub(crate)` would let both share one implementation; that file is outside this brief.
4. **`rust-version`.** The workspace declares 1.92, but `sevenz-rust2 0.27.0` requires 1.93
   [read: its `Cargo.toml`]. The pinned 1.95.0 toolchain builds it. Bumping
   `[workspace.package] rust-version` is outside A1's Output; suggest changing it to 1.93.
5. **`unsafe` in a dependency.** See the crate notes: `lzma-rust2`'s `optimization` feature,
   enabled by `sevenz-rust2`, contains assembly. If "no `unsafe` in new dependencies" is a hard
   rule, the alternatives are an older `sevenz-rust2` without that feature, or no 7z.
6. **`bzip2-rs`** is unmaintained but safe, small and licence-clean. The maintained `bzip2` would
   require allowing `bzip2-1.0.6` in `deny.toml`; that question was left alone.
7. **7z fixtures.** No 7z command-line tool is installed here, so 7z tests use the crate in both
   directions. An encrypted 7z (content or header) could not be made; the refusal path is read
   from the crate's AES coder detection and is untested.
8. **Zip's deprecated `Unsupported` variant.** `CompressionMethod::Unsupported(id)` is deprecated
   but still the only way to read the method number; one expression carries
   `#[allow(deprecated)]` with a comment.

## Outside this brief / next

- Nothing needs a live app session for A1; A2 (browsing) is written against this API.
- `deny.toml` was not edited; it needed no comment.
- `docs/notes/P2ay.md` is the only documentation added.
- The shared checkout was treated as read-only outside the Output list: no git, no app launch,
  no `dbus-run-session`, no `sudo`. `Cargo.lock` changed only through cargo.
## Claude's review (Nov 29)

Reviewed in an isolated git worktree at `HEAD` (7c10c97) holding only P2ay's files, because
P2az's work is in the same main folder.

**The safety code is sound:**
- `path::place` refuses absolute names, `..`, NUL bytes and drive letters, and drops `.` and
  empty parts.
- Before anything is created, extract checks every component under the target with
  `symlink_metadata`, caching the answer; a symlink anywhere in the path refuses the entry.
- It never creates links or special files.
- Files are written to a temp name and placed with `rename` (Replace) or `hard_link`
  (Skip / KeepBoth).
- Limits are charged as bytes arrive, so a lying header still stops.
- Create never overwrites.

The crate choices (pure Rust, defaults off, cargo deny clean) and the notes' trade-offs are
accepted:
- `bzip2-rs` is unmaintained but safe and decode-only;
- `lzma-rust2`'s assembly, which `sevenz-rust2` switches on, is `unsafe` in a dependency, not
  in `fm-core`;
- Gimbal already depends on large `unsafe` crates (gtk-rs), and CLAUDE.md's `forbid` rule is
  for our own crates.

**Fixed in review:**
1. **`packaging/debian/copyright` was stale.** `release.sh:250-252` refuses to release when the
   crate credits don't match `Cargo.lock`, and P2ay added 35 crates (the seven direct ones and
   their dependencies). Regenerated with the project's own
   `cargo metadata ... | python3 -I scripts/copyright-crates.py --write`. The check now exits 0.
2. **`rust-version` 1.92 → 1.93** in `[workspace.package]`, because `sevenz-rust2 0.27.0`
   requires 1.93 (the notes' point 4). The distro cargo is 1.93.1, and releases use 1.95.0.

**Left as the notes describe:** the private copy of the KeepBoth naming (point 3; sharing it
means making `fileops`'s helpers `pub(crate)`, which A3 can do) and the untested encrypted-7z
path (point 7; no tool to make a fixture).

**Gates (worktree, after the fixes):** `scripts/check.sh` exit 0, 1238 passed, 0 failed, 31
ignored. That's the agent's 1247 minus P2az's 9 tests from the shared folder. The archive tests
passed three runs in a row (38 each).

No live check: A1 has no UI. A2 (browsing) is next.

**Fixed in review, at Kyle's request (Nov 29): the bzip2 decoder.** `bzip2-rs 0.1.2` was
unmaintained (last release February 2021). It was memory-safe, but no fixes would ever come. It's
replaced by the maintained `bzip2 = "=0.6.1"` (Trifecta Tech Foundation, MIT OR Apache-2.0), whose
default backend `libbz2-rs-sys 0.2.7` is a pure-Rust port of libbzip2. No C library: `bzip2-sys`
isn't in the lock.
- `tarfmt.rs` uses `bzip2::read::MultiBzDecoder`, so concatenated bzip2 streams (as `pbzip2`
  writes them) read as one, like the gzip path's `MultiGzDecoder`.
- `deny.toml` now allows `bzip2-1.0.6`, the backend's license, with Kyle's approval and a reason
  comment. Its four conditions are BSD-style, with no copyleft and no advertising clause; read from
  the crate's `LICENSE`.
- The crate credits were regenerated, and `copyright-crates.py` and `cargo deny check` are clean.
- The `.tar.bz2` fixture still lists and extracts in the combined read test.
- Gates: `scripts/check.sh` exit 0, 1238 passed, 0 failed, 31 ignored.
