# P2bc · Build Gimbal Files from source on NixOS

## Flake and source

- **[read]** The flake exposes `packages.x86_64-linux.gimbal-files`, its `default`
  alias, and the same derivation as `checks.x86_64-linux.gimbal-files`.
  `rustPlatform.buildRustPackage` reads the version from the Cargo workspace,
  vendors dependencies from `Cargo.lock`, and builds the `fm-ui` and `fm-cli`
  binaries in the release profile.
- **[read]** The sole input is `nixos-26.11`, locked to
  `8ce6465c7afa9179ae4f6d785e1f06dc1a5a6862`, the pin used by gimbal-nix.
- **[read]** The fileset includes `Cargo.toml`, `Cargo.lock`, `crates/`
  (workspace code, embedded SVGs and test fixtures), `packaging/` (install
  data and the minisign public key), and `LICENSE`. The compile-time
  `include_str!` and `include_bytes!` paths all stay within `crates/`.
  `crates/fm-core/build.rs` reads the key from `packaging/minisign.pub`.
  `target/`, `dist/`, `spike/`, `docs/`, `tools/`, and `scripts/` are
  outside the fileset. The VM received the same source set plus the two flake
  files.
- **[read]** `doCheck = false` keeps the package build independent of a
  graphical session, GVfs, and a session bus. The full Rust gate runs separately
  with the repository's 1.95.0 toolchain. The build check exercises the package
  derivation and the tests retain their existing display and service guards.

## Build inputs

| Input | Reason |
| --- | --- |
| `pkg-config` | **[read]** The Rust `-sys` crates use it to resolve the pinned GTK, libadwaita, GLib and GIO APIs and the Wayland client library. |
| `wrapGAppsHook4` | **[read]** Adds the GTK application environment, including schema and GIO module search paths. The hook wraps the installed executables in fixup. |
| `glib` | **[read]** Supplies the GLib, GObject and GIO APIs used in the core and UI. |
| `gtk4` | **[read]** Supplies GTK, GDK Wayland and GSK. The pinned GTK derivation propagates Cairo, GdkPixbuf, Graphene and Pango, which the bindings also use. |
| `libadwaita` | **[read]** Supplies the UI toolkit required by `libadwaita-sys`. |
| `wayland` | **[read]** Supplies `wayland-client.pc` and the client library for the system Wayland backend selected by `gdk4-wayland`. |

**[observed]** The locked Cargo dependency graph uses `libbz2-rs-sys`,
`lzma-rust2`, `ruzstd`, `zip` with the Rust `flate2` backend, and
`sevenz-rust2`. The package built without adding any archive C library.
GVfs comes from `services.gvfs.enable` in gimbal-nix. The Nix build also
succeeded without explicitly adding the old Debian repack's C++ runtime or
`libglvnd`.

## Installed files

**[observed]** The VM build produced the following files. The right column
lists the corresponding paths in the rebuilt Debian package.

| Nix `$out` | Debian main package |
| --- | --- |
| `bin/gimbal-files` and `bin/gimbal-files-cli` | `usr/bin/gimbal-files` and `usr/bin/gimbal-files-cli` |
| `bin/.gimbal-files-wrapped` and `bin/.gimbal-files-cli-wrapped` | — |
| `share/applications/io.github.kcanady21.GimbalFiles.desktop` | Same path under `usr/` |
| `share/icons/hicolor/scalable/apps/io.github.kcanady21.GimbalFiles.svg` | Same path under `usr/` |
| `share/xdg-desktop-portal/portals/gimbal.portal` | Same path under `usr/` |
| `share/dbus-1/services/org.freedesktop.FileManager1.service` | `usr/share/dbus-1/services/io.github.kcanady21.GimbalFiles.FileManager1.service` |
| `share/dbus-1/services/org.freedesktop.impl.portal.desktop.gimbal.service` | Same path under `usr/` |
| — | `usr/share/doc/gimbal-files/changelog.Debian.gz` and `usr/share/doc/gimbal-files/copyright` |

- **[read]** The omitted files are Debian package records. The Nix derivation
  carries GPL-3.0-or-later metadata and includes the project license in the
  build source. Debian control data and the separately built `dbgsym`
  package belong to the Debian packaging workflow.
- **[read]** The same FileManager1 service source is installed under the
  bus-name filename only on Nix. Debian keeps the app-ID filename to avoid a
  conflict with Nautilus. Both Nix service entries use `substituteInPlace
  --replace-fail` to require the original `/usr/bin/` path and replace it
  with `$out/bin/`.
- **[observed]** The service entries point to the same public
  `$out/bin/gimbal-files` executable with `--portal` and
  `--gapplication-service`. Both flags worked through the GApps wrapper in the
  VM. The package contains no dedicated portal launcher. The wrapper adds GIO
  and XDG data paths and leaves the toolkit portal logic to `portal::run()`.
- **[observed]** The public release key's base64 line was found in
  `$out/bin/.gimbal-files-wrapped`. The installed CLI returned version
  `0.1.9` from the workspace.

## Update behavior

- **[read]** A canonical executable below `/nix/store/` takes precedence
  over a tarball install marker. The app identifies the resulting install as
  `nix`, disables Settings update controls, and skips both scheduled and
  manual GitHub checks. Settings reads “Updates are managed by Nix. On Gimbal
  OS, run gimbal update.”
- **[observed]** The Rust tests cover the store path, precedence over a
  matching marker, rejection of a neighboring lookalike path, and the Settings
  status string. The running VM binary logged `install kind nix`.

## Verification and handoff

- **[observed]** In the VM, `nix build -L .#gimbal-files` took 1m 26.445s
  wall time, including 1m 21s in the build phase. `nix flake check -L` passed
  in 1.188s with the package cached. An explicit build of the check attribute
  passed. `nix path-info -Sh .#gimbal-files` reported 899.7 MiB for
  `/nix/store/airbgskkaxrldjy1fs3kgnw0pijj9hvv-gimbal-files-0.1.9`.
- **[observed]** `scripts/check.sh` passed fmt, clippy, workspace tests,
  release build and cargo deny. Totals were 1,308 passed, 0 failed and
  36 ignored. The gate used the regular host execution environment after
  the command sandbox denied Unix-socket binds in existing fm-agent tests.
- **[observed]** `scripts/test-deb.sh` passed reproducible builds, the
  dbgsym checks and the scratch signed apt repository. The rebuilt
  `.deb` matched the released `v0.1.9` path, mode and owner manifest.
  `scripts/test-install.sh` passed. Re-running the tarball staging block
  in scratch produced the same path manifest as `v0.1.9`. The existing
  release archives retained their original SHA-256 hashes.
- **[observed]** The temporary Gimbal NixOS generation used the checkout as
  a `path:` flake input. The regular VM user bus activated both services
  during a headless Mango Wayland session. The main window rendered in
  light and dark. `ShowItems` activated the source-built service and selected
  `selected.txt`. The cold OpenFile, warm OpenFile, and cold SaveFile
  request paths returned in 0.105s, 0.001s, and 0.121s. All three opened a
  Gimbal picker and SaveFile showed the requested `test.txt`. The warm Open
  used the original backend PID and the cold Save started a new one.
- **[observed]** The live Settings label, read through GTK accessibility,
  displayed the Nix wording. The PNGs in the handoff show both main-window
  styles, FileManager1 selection, Trash, and the picker requests.
- **[observed]** A D-Bus-launched Gimbal initially lacked the system GVfs
  module and its Trash listing failed. NixOS's GVfs module supplies
  `GIO_EXTRA_MODULES` through the PAM environment. The VM's lingering
  systemd user manager had no copy. The handoff patch exports the configured
  system value through `environment.d`. After deployment, the manager and
  the activated Gimbal process both had the GVfs module path and Trash
  successfully listed zero items. The isolated session's `gio mount`
  for `admin://` returned “Permission denied”. A successful administrator
  tab remains for review in an authenticated desktop session.
- **[observed]** `tools/deploy switch` returned the VM to
  `imjxr63zkvspm0pzvd8hks46iq1krfaq-nixos-system-gimbal-vm-26.11.20261128.8ce6465`.
  Both the active system and boot profile resolved to that generation.
  The scratch compositor and desktop targets were stopped.
- **[observed]** The first launch attempt hit the running VM's disk lock after
  the launcher had removed the monitor and serial socket paths. Both console
  sockets were inaccessible afterwards. SSH and VNC remained available, and
  screenshots came from the guest Wayland session. The existing VM process
  stayed up.
- **[observed]** `P2bc-gimbal-nix.patch` applies cleanly to gimbal-nix
  `main` at `f4c7ae1`. The initial scratch copy predated that commit and
  failed in its preexisting greetd PAM configuration. The tests used the
  corrected baseline. The release patch declares the `v0.1.10` input with
  `nixpkgs.follows`, wires its package into the existing desktop module, and
  removes the Debian repack derivation.
- **[read]** Apply the patch after `v0.1.10` is published as the first tag
  carrying the flake. Run `nix flake update gimbal-files` and include the
  resulting gimbal-nix lock change. For later releases, change the input tag,
  update that lock entry, and rebuild the system. Run `nix flake check`
  before tagging a Gimbal Files release that changes packaging.

## Claude's review (Nov 29)

**Verdict: approved, no code changes.** One decision for Kyle (the GVfs environment entry) and
one VM housekeeping item.

Checked [observed]:
- `scripts/check.sh` with 1.95.0: **1308 passed, 0 failed, 36 ignored** (matches).
- `flake.nix` matches the brief: nixpkgs `nixos-26.11` locked to gimbal-nix's `8ce6465`,
  version from `Cargo.toml`, fileset of `Cargo.toml`, `Cargo.lock`, `crates/`, `packaging/`,
  `LICENSE`, both binaries, `doCheck = false` with the reason, the FileManager1 bus-name file on
  Nix only, `--replace-fail` on both services, no portal wrapper.
- Every `include_str!` / `include_bytes!` path is inside `crates/`, and the archive crates
  are pure Rust, so the six build inputs are the whole list.
- `InstallKind::Nix`: `Path::starts_with` compares components, so `/nix/store-other` stays
  Development (tested). Nix wins over a tarball marker, and scheduled checks, manual checks and
  the Settings switch all go through the new `checks_unavailable`.
- The closure is 899.7 MiB, against 895.3 MiB for the 0.1.8 repack still in the VM. It's the
  GTK stack, not a leak from the build.
- The VM runs the committed generation `imjxr63z…` (`system-31-link`), and both store paths
  are present.
- `git apply --check` of `P2bc-gimbal-nix.patch` is clean on gimbal-nix `main` (`f4c7ae1`).
- Screenshots: the Save picker with `test.txt` prefilled, and the main window in dark mode.

For Kyle:
1. **The patch adds a GVfs environment entry beyond the brief.** It adds
   `environment.d/60-gimbal-files-gvfs.conf` (`GIO_EXTRA_MODULES` = the system GVfs module path)
   for the systemd user manager. The reason is real: a D-Bus-activated Gimbal (FileManager1, the
   portal) starts from the user manager, which didn't inherit the PAM session's
   `GIO_EXTRA_MODULES`, so its Trash listing failed in the VM. The old repack had the same gap.
   The entry applies to every user service, not only Gimbal. That matches what a login session
   already has, and it's a gimbal-nix change, so it goes through that workflow. I'd keep it.
2. **VM consoles.** A second `run-vm.sh` start while the VM was running hit the disk lock, but
   only after the script's `rm -f` of `serial.sock` and `monitor.sock`. `serial.sock` is gone,
   and the `monitor.sock` on disk is a stale one from the failed start. The running VM is fine
   over SSH and VNC; `vmctl.py` needs a VM restart. `run-vm.sh` should check for a running VM
   before removing anything (a gimbal-nix tools fix).
3. The `admin://` check in the VM is still open: it needs an authenticated desktop session.

Order after commit: release 0.1.10, then apply the patch in gimbal-nix and run
`nix flake update gimbal-files`.

**Update (Nov 29):** the next release was numbered **0.2.0**, not 0.1.10, so the first tag
with the flake is `v0.2.0` (`5a0caf3`). The README and `P2bc-gimbal-nix.patch` now pin
`v0.2.0`.
