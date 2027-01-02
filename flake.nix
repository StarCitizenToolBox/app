{
  description = "StarCitizenToolBox (SC汉化盒子) development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      devShells = forAllSystems (
        pkgs:
        let
          # What rune loads at runtime: the window, the GPU and, through
          # fontconfig, system fonts for scripts ours has no glyphs of.
          libs = with pkgs; [
            vulkan-loader
            libGL
            libxkbcommon
            # Sound: PulseAudio or PipeWire, else ALSA.
            libpulseaudio
            alsa-lib
            wayland
            libx11
            libxcursor
            libxrandr
            libxi
            libxcb
            fontconfig
            dbus
            udev
            # Videos of plugins, loaded when the first one plays.
            ffmpeg-headless.lib
          ];
          # What crates/web-window is linked with.
          web = with pkgs; [
            webkitgtk_4_1
            gtk3
          ];
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              rustup
              pkg-config
              git
              # For the schemas of the game's telemetry.
              protobuf
            ];
            buildInputs = libs ++ web;
            LD_LIBRARY_PATH = "/run/opengl-driver/lib:${pkgs.lib.makeLibraryPath (libs ++ web)}";
            # HTTPS in web pages.
            GIO_EXTRA_MODULES = "${pkgs.glib-networking}/lib/gio/modules";
            shellHook = ''
              # One build folder for every worktree, outside an NTFS checkout.
              export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-$HOME/.cache/sctoolbox-v4/target}"
            '';
          };
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
