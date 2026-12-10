# SPDX-License-Identifier: GPL-3.0-or-later
{
  description = "Gimbal Files, a GTK file manager and file chooser for Wayland";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs = { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;
      gimbal-files = pkgs.rustPlatform.buildRustPackage {
        pname = "gimbal-files";
        version = (lib.importTOML ./Cargo.toml).workspace.package.version;

        # Keep the workspace (including embedded assets), the release key and
        # install data, and the project's license in the build source.
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./crates
            ./packaging
            ./LICENSE
          ];
        };
        cargoLock.lockFile = ./Cargo.lock;
        cargoBuildFlags = [ "-p" "fm-ui" "-p" "fm-cli" ];

        nativeBuildInputs = [ pkgs.pkg-config pkgs.wrapGAppsHook4 ];
        buildInputs = [ pkgs.glib pkgs.gtk4 pkgs.libadwaita pkgs.wayland ];

        # The workspace tests exercise a display, GVfs and a session bus.
        doCheck = false;

        postInstall = ''
          app=io.github.kcanady21.GimbalFiles
          services="$out/share/dbus-1/services"
          install -Dm644 "packaging/$app.desktop" "$out/share/applications/$app.desktop"
          install -Dm644 "packaging/icons/$app.svg" "$out/share/icons/hicolor/scalable/apps/$app.svg"
          install -Dm644 packaging/portal/gimbal.portal "$out/share/xdg-desktop-portal/portals/gimbal.portal"
          install -Dm644 "packaging/dbus/$app.FileManager1.service" "$services/org.freedesktop.FileManager1.service"
          install -Dm644 packaging/dbus/org.freedesktop.impl.portal.desktop.gimbal.service \
            "$services/org.freedesktop.impl.portal.desktop.gimbal.service"
          substituteInPlace "$services/"*.service --replace-fail /usr/bin/ "$out/bin/"
          # P2bt: the administrator helper's password prompt, in plain words.
          policy="$out/share/polkit-1/actions/$app.policy"
          install -Dm644 "packaging/polkit/$app.policy" "$policy"
          substituteInPlace "$policy" --replace-fail /usr/bin/ "$out/bin/"
        '';

        meta = {
          description = "GTK file manager and file chooser for Wayland";
          homepage = "https://github.com/Kcanady21/gimbal-files";
          license = lib.licenses.gpl3Plus;
          mainProgram = "gimbal-files";
          platforms = [ system ];
        };
      };
    in
    {
      packages.${system} = {
        inherit gimbal-files;
        default = gimbal-files;
      };
      checks.${system} = { inherit gimbal-files; };
    };
}
