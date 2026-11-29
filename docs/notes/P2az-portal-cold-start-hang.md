# P2az: the file-chooser portal cold start

## What changed

- `crates/fm-ui/src/portal/mod.rs`: `portal::run()` now calls
  `disable_toolkit_portals()` before it builds the `adw::Application`. That
  function calls `gtk::disable_portals()` and sets `ADW_DISABLE_PORTAL=1` for
  this process only. The main file manager is untouched and still uses the
  Settings portal normally.
- `packaging/dbus/io.github.kcanady21.GimbalFiles.FileManager1.service` was
  renamed to `packaging/dbus/org.freedesktop.FileManager1.service`, matching
  its `Name=` line. `scripts/build-deb.sh`, `scripts/release.sh`,
  `scripts/install.sh`, `scripts/test-deb.sh` and `scripts/test-install.sh`
  follow the new name.

## Root cause [observed + read]

The first cold `FileChooser` call after login fails because the frontend and
the backend wait for each other, not because the picker window is slow:

1. `xdg-desktop-portal` starts and calls
   `xdp_dbus_impl_file_chooser_proxy_new_sync()` in
   `file_chooser_init()` (xdg-desktop-portal 1.22.1, `src/file-chooser.c:903`).
   That synchronous proxy creation activates
   `org.freedesktop.impl.portal.desktop.gimbal` and blocks the frontend's main
   thread until the name is owned or 25 s pass.
2. The activated picker starts GTK. GDK's
   `ensure_portals_app_id_registered()` (`gtk-4.22.4/gdk/gdk.c:569` →
   `check_portal_interface()` at `:502`) reads
   `org.freedesktop.host.portal.Registry` with
   `g_dbus_connection_call_sync(..., 25000, ...)` (`gdk.c:527-535`). The
   question is queued to the frontend's main thread, which is still blocked in
   step 1. GDK waits its full 25 s and then gives up.
3. libadwaita independently does the same thing: its Settings portal
   implementation uses `g_dbus_proxy_new_for_bus_sync()`
   (`adw-settings-impl-portal.c:265`) and `g_dbus_proxy_call_sync()`
   (`:57`). With only GTK's portals disabled, the picker still blocks 25 s.
4. The frontend's 25 s timeout expires first. It logs
   `Failed to create file chooser proxy: ... Timeout was reached`, never
   exports `org.freedesktop.portal.FileChooser`, and the first Open or Save
   fails. The backend finally owns its name just after the frontend gave up.

Disabling **both** toolkit portal paths is necessary: with only
`GDK_DEBUG=no-portals` the start still took 25.08 s, and with only
`ADW_DISABLE_PORTAL=1` it took 25.07 s. With both, it took 0.11 s.

## Evidence [observed]

VM: Gimbal NixOS test VM, Mango session, xdg-desktop-portal 1.22.1,
GTK 4.24.1, the stock 0.1.8 binary and a user D-Bus service with **no**
wrapper.

### Before, both toolkits using portals

```text
$ systemctl --user stop xdg-desktop-portal.service
$ pkill -f 'gimbal-files --portal'
$ time systemctl --user start xdg-desktop-portal.service
start: 1795971391.214
end:   1795971416.476        # 25.26 s

journalctl --user -u xdg-desktop-portal.service
... Failed to create file chooser proxy: Error calling StartServiceByName
    for org.freedesktop.impl.portal.desktop.gimbal: Timeout was reached

~/.local/state/gimbal-files/logs/portal.log
2026-11-29T11:56:56.605 [gimbal 25.177] portal: picker start: 0.1.8; ...
```

An earlier run that called `FileChooser.OpenFile` directly showed the GDK side
of the wait:

```text
2026-11-29T11:56:03.006 [gimbal 25.042] glib: Gdk warning: Cannot get portal
    org.freedesktop.host.portal.Registry version: Timeout was reached
```

`busctl --user introspect org.freedesktop.portal.Desktop
/org/freedesktop/portal/desktop` showed no `org.freedesktop.portal.FileChooser`
interface after that start.

### Isolation: only GTK disabled [observed]

`Exec=env GDK_DEBUG=no-portals gimbal-files --portal`:

```text
start->end = 25.08 s
2026-11-29T12:03:18.611 [gimbal 25.033] portal: picker start: ...
```

### Isolation: only libadwaita disabled [observed]

`Exec=env ADW_DISABLE_PORTAL=1 gimbal-files --portal`:

```text
start->end = 25.07 s
2026-11-29T12:03:48.922 [gimbal 25.053] portal: picker start: ...
```

### After the fix, no wrapper, stock 0.1.8 + P2az build [observed]

Built the `.deb` locally and installed it through a temporary NixOS test
generation whose `gimbal-files` package only renamed/substituted the service
files: no `makeWrapper`, no `GDK_DEBUG`, no `ADW_DISABLE_PORTAL` in the
activation file. The VM was returned to the committed generation afterwards.

```text
$ systemctl --user stop xdg-desktop-portal.service
$ pkill -f 'gimbal-files --portal'
$ systemctl --user start xdg-desktop-portal.service
start: 1795971546.870
end:   1795971546.977        # 0.107 s

portal.log
[gimbal 0.036] portal: picker start: 0.1.8; ...
[gimbal 0.039] portal: owning org.freedesktop.impl.portal.desktop.gimbal

busctl --user introspect ... | grep FileChooser
org.freedesktop.portal.FileChooser         interface
```

Full cold request (frontend and backend both stopped, a long-lived client
activated the frontend):

```text
request=/org/freedesktop/portal/desktop/request/1_150/t
backend start: 11:59:46.217, owned: 11:59:46.220
journal: no "Failed to create file chooser proxy"
```

Warm second request, same backend process:

```text
[gimbal 33.054] window: opened picker window 4
```
(33 ms after the call; the earlier cold one took about 0.15 s including the
first window.)

## Fix notes

`disable_toolkit_portals()` is called at the top of `portal::run()`
(`crates/fm-ui/src/portal/mod.rs:71-80`, called at `:86`):

- `gtk::disable_portals()` is the gtk4-rs 0.11.5 wrapper for
  `gtk_disable_portals()`, added in GTK 4.18
  (`~/.cargo/registry/src/.../gtk4-0.11.5/src/auto/functions.rs:69`). GTK's
  header says it must be called before `gtk_init`; the wrapper enforces that
  with `assert_not_initialized!()`. `portal::run()` is reached before any GTK
  call in `main`, so the assertion holds.
- `ADW_DISABLE_PORTAL=1` is libadwaita's own switch
  (`adw-settings-impl.c:342-346`). It is read with `g_getenv` when the
  settings implementation is built, which happens after this point.
- `std::env::set_var` is `unsafe` in edition 2024 because another thread could
  read the environment during the change. At this point the process is still
  single-threaded: `main` has only parsed `--portal`, and no GTK, GLib or
  libadwaita function has run. The `SAFETY` comment says this; the function
  carries `#[allow(unsafe_code)]` because the workspace denies the lint by
  default.

The picker still follows the desktop through Noctalia's
`~/.config/gtk-4.0/noctalia.css`, which the existing `look::theme` watcher
reloads. Dark and light screenshots are below. On a GNOME-style desktop the
same values come from `org.gnome.desktop.interface` GSettings (libadwaita) and
GTK's GSettings backend. Neither path is the main app's Settings portal path,
which is unchanged.

## Packaging rename

`org.freedesktop.FileManager1.service` now matches its `Name=` line. The
`.deb` content, install and uninstall tests pass with the new name. The
tarball installer also removes the 0.1.8 filename on install and uninstall, so
an upgrade cannot leave two files claiming the same bus name; `test-install.sh`
covers that. On the NixOS VM (dbus-broker) `ShowItems` activated the renamed service and selected
`/tmp/portal-client.c`:

```text
$ busctl --user call org.freedesktop.FileManager1 \
    /org/freedesktop/FileManager1 org.freedesktop.FileManager1 ShowItems \
    ass 1 "file:///tmp/portal-client.c" ""
rc=0
... launch: command line selected 1 file(s) in /tmp: ["portal-client.c"]
```

A private `dbus-daemon` with a scratch service directory also activated the
name from a file called `org.freedesktop.FileManager1.service` (stub `Exec`
logged its start), which shows the filename is not part of dbus-daemon's
lookup; it keys on `Name=`. The real `ShowItems` path was not run on the
Ubuntu host because the brief forbids installing the package there.

## What I verified

- `PATH="$T:$PATH" ./scripts/check.sh` — fmt, clippy, tests, release build and
  `cargo deny` all pass.
- `./scripts/test-deb.sh` — PASS (reproducible `.deb`, dbgsym, signed
  two-version repo, scratch apt).
- `./scripts/test-install.sh` — PASS (install, reinstall, uninstall, odd
  paths, `--data-dir`).
- Live, in the VM, with the local P2az `.deb` and **without** the wrapper:
  - cold start of the frontend: 0.107 s, FileChooser exported;
  - full cold OpenFile: request returned immediately, dialog drawn;
  - full cold SaveFile with `current_name=test.txt`: dialog drawn with
    `test.txt` in the name entry;
  - warm second OpenFile: 33 ms to the window;
  - dark and light screenshots;
  - `ShowItems` through the renamed activation file on dbus-broker.
- The VM was returned to the committed generation
  (`20pj9394...-nixos-system-gimbal-vm-26.11...`) and Noctalia was set back to
  dark mode.

## Not verified, and questions

- **Zen on the VM.** The VM has no Zen package (it is in the laptop profile,
  `packages/zen.nix`), and opening a real file input needs a click. I did not
  install Zen or inject input. A real app's dialog remains for Claude/Kyle to
  check, as in report 04.
- **Ubuntu `ShowItems`.** Not run on the host, as above. The file name and
  `Name=` now agree; the NixOS side is proven.
- **Other desktops.** Disabling libadwaita's Settings portal means a desktop
  that implements color scheme/accent only through the portal and has no
  GSettings equivalent would fall back to libadwaita's defaults. Gimbal OS
  uses Noctalia's GTK CSS and Ubuntu uses GNOME GSettings; both are covered.
  If Kyle wants portal-only desktops covered too, the alternative is to make
  the backend answer the frontend before any toolkit starts, which would need
  a much larger lifecycle change.

## gimbal-nix follow-up (not changed here)

The 0.1.8 Nix package's `mv` of `io.github.kcanady21.GimbalFiles.FileManager1.service`
will fail once 0.1.9 installs the already-correct name, and the
`.gimbal-files-portal` wrapper becomes unnecessary. Both belong in the 0.1.9
gimbal-nix handoff.

## Manual cold-start check (for Claude or Kyle)

No automated cold-start test was added: it needs a real session bus, the portal
frontend and a disposable desktop session, and `scripts/check.sh` cannot own
that. The exact check used above:

```bash
export XDG_RUNTIME_DIR=/run/user/1000
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus

# 1. Make both sides cold. The system service file must have no wrapper.
systemctl --user stop xdg-desktop-portal.service
pkill -f 'gimbal-files --portal'

# 2. Start the frontend; it synchronously activates the backend.
time systemctl --user start xdg-desktop-portal.service
journalctl --user -u xdg-desktop-portal.service -n 30 --no-pager \
    | grep 'file chooser proxy'
busctl --user introspect org.freedesktop.portal.Desktop \
    /org/freedesktop/portal/desktop | grep FileChooser
```

Before the fix: about 25 s and `Failed to create file chooser proxy: ...
Timeout was reached`. After: about 0.1 s, no failure, and the interface exists.

For an actual dialog, use a client that keeps its bus connection open. `gdbus call` is not enough: it exits as soon as the request path returns, and the
portal then closes the request, so the dialog disappears immediately. The
check above used a small C/GIO client that called `FileChooser.OpenFile` or
`SaveFile`, subscribed to `org.freedesktop.portal.Request.Response`, and ran a
`GMainLoop` until the response. Build it against glib's `gio-2.0` pkg-config
file, then:

```bash
./portal-client open "Cold open"                 # OpenFile
./portal-client save "Cold save" "test.txt"      # SaveFile with current_name
```

Take the screenshot while the helper is running, then kill the helper to close
the request. A warm second request uses the same backend process and should
draw in tens of milliseconds.

The VM test build was a temporary `deploy test` generation whose Nix package
skipped `makeWrapper` and used the locally built
`dist/gimbal-files_0.1.8_amd64.deb`. Afterward `deploy switch` restored the
committed generation.

---

## Claude's review (Nov 29)

**The code fix: approved as written.**
- `portal::run()` calls `disable_toolkit_portals()` before any GTK, GLib or libadwaita call. `main()` only reads `args_os` before branching to it, and std starts no threads, so the single-threaded `set_var` SAFETY claim holds. **[read]**
- `gtk::disable_portals` is in gtk4 0.11.5 (`src/auto/functions.rs:68-72`). **[read]**
- This is fm-ui's one new `unsafe` block, with a `// SAFETY:` comment as CLAUDE.md requires.
- Gates: `scripts/check.sh` passed with 1261 passed, 0 failed and 33 ignored. **[observed]**

**The packaging rename: reverted (Kyle, Nov 29).** Brief step 3 came from my own nit in a Gimbal NixOS review, and it was wrong for the `.deb`.
- On Ubuntu, `nautilus` already owns `/usr/share/dbus-1/services/org.freedesktop.FileManager1.service` (`dpkg -S`). Kyle's desktop has both files today. **[observed]**
- A `.deb` shipping that path would be refused by dpkg as a file conflict wherever Nautilus is installed, which would block installing or upgrading to 0.1.9.
- D-Bus finds a service by `Name=`, not by its filename, as this report confirmed. The app-id filename is therefore correct.
- I restored `packaging/dbus/io.github.kcanady21.GimbalFiles.FileManager1.service` and the five scripts to HEAD, and removed the new file. The content was byte-identical. `scripts/test-install.sh` passes. **[observed]**
- The NixOS package keeps its own `mv` to the bus-name filename, which keeps working with 0.1.9 unchanged. The gimbal-nix follow-up after 0.1.9 only has to drop the `.gimbal-files-portal` wrapper.
- The "Packaging rename" section above records what the agent tried. It is not what ships.

**Still open:**
- Zen's real Open dialog on the VM (it needs a click).
- Desktops whose colour scheme exists only in the Settings portal, accepted for now as the report explains.
