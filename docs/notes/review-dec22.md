# Fixes from the Dec 22 review

Kyle, Dec 22: "Build the fixes here", after a review of the Gimbal OS code. Built by Claude on
0.5.0 (`ed594ff`). Everything is in fm-core's `fileops`; no setting, dialog or wording changed.

## What was wrong

- **Resume could delete an edited original.** A move between drives was stopped (crash, power
  cut), the original was edited, then Resume was pressed. Resume judged the old partial copy by
  its size and last megabyte only, so it finished the old version and removed the edited original.
- **Resume could delete an edited copy.** A file that was finished before the stop, then edited at
  its new place, was treated as a bad copy and replaced.
- **Undo of a move with Replace** moved the item back but left the replaced one in the Trash.
- **File names over 242 bytes** couldn't be copied between drives: `.<name>.gimbal-part` was
  longer than the 255 bytes a name may have.

## What it does now

- A copy of 8 MiB or more writes a small note, `<job>.partial`, beside the job's journal before
  its first byte: which file, its size and its two times to the nanosecond. A resume continues a
  partial only when the original is still exactly that one, else it starts the file over. Smaller
  files always start over.
- What a resume finds under the final name is one of three things (`finished_copy`):
  - **whole**: the same as the original, so the original may go;
  - **spoiled**: a small file whose contents never reached the disk (empty, zeros, or the
    original's time with other bytes), so it's copied again;
  - **changed**: one of the two was edited. Nothing is removed, and the job says so.
- A Trash copy this run didn't make itself is never discarded.
- An original written to *during* its copy is compared byte by byte before it's removed.
- Undo of a move with Replace also brings the replaced item back from the Trash.
- A long name's partial gets a shortened name ending in a number made from the whole name.

## Checked

- **[observed]** `scripts/check.sh`: "all checks passed". The new tests (`tests/interrupted.rs`,
  `fileops/tests.rs`, `durable.rs`) fail on the old code.
- **[observed]** Live, the release build on a private headless Mango with its own bus, home and
  settings: a 3 GB move from tmpfs to btrfs, killed at 2.7 GB. The original's first bytes were
  changed (same size), the app started again, **Resume** clicked. The moved file starts with the
  edit and has none of the old bytes; the original went only then; the journal is gone.
  Script and picture: `gimbal-manager-prompts/review-dec22-logs/`.

## Not checked

- A real power cut, and FAT, exFAT or NTFS drives. Their coarser file times are covered only by a
  unit test.

## Released

**Released Dec 22, 2026 as 0.5.1** (Kyle: "Release them"), together with the other apps' review
fixes: Gimbal Manager 0.75.0 (`0eaea01`), Gimbal Files 0.5.1 (`5ad1c1d`), Gimbal Text 0.1.3
(`5032db3`). gimbal-nix main = stable = `1daf176`, cache `381e7ab` (15 paths, verified). On the
release commit: 1,498 tests passed, none failed; fmt, clippy, the release build and `cargo deny`
passed. Kyle's whole system was built before `stable` moved.
