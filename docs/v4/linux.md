# Linux: Wine and Proton prefixes

English | [中文](linux_zh.md)

The game's Windows side (launcher, its log, shader cache, EAC data) is in a Wine prefix; the game itself may be outside. Code: `crates/core/src/wine.rs`, interface: `crates/app/src/wine.rs`. Windows does not show these settings.

## Settings

| Setting | Meaning | Detected |
| --- | --- | --- |
| Wine prefix | The folder with `drive_c`. Also accepted: a folder inside `drive_c`, Steam's `compatdata/<id>` (`pfx`), the outer folder of nix-citizen (`prefix`) | See below |
| User folder in the prefix | `drive_c/users/<name>`, with Proton `steamuser` | The user with the latest launcher log, then `steamuser`, then the system's user name |
| Launch command | Starts the RSI Launcher through `sh -c` | From the tool that made the prefix |

## Detection of the prefix

1. The one in the settings, if it still exists.
2. The prefix around the chosen launcher folder, then around the chosen game folder.
3. Of the following places, one with a launcher: first where the launcher's log mentions the chosen game, then the last used.
   - `$WINEPREFIX`
   - LUG Helper: `~/.config/starcitizen-lug/winedir.conf`
   - RSI Launcher Flatpak (`io.github.mactan_sc.RSILauncher`)
   - Prefixes in the game configurations of Lutris, Heroic and Faugus, also as Flatpaks
   - `~/Games/*` (LUG Helper, nix-citizen), `~/Games/umu/*`, default folders of Heroic, Faugus and Bottles
   - `steamapps/compatdata/*/pfx` in all Steam libraries, also as a Flatpak
   - `~/.wine`

Paths in logs are converted: `C:` to `drive_c`, `Z:` to `/`, other drives through `dosdevices`, ignoring case.

## Starting the launcher

In this order: `sc-launch.sh` (LUG Helper), `flatpak run`, `rsi-launcher` / `star-citizen` (nix-citizen), `steam://rungameid/…`, `umu-run`. If none applies, a command must be entered. Efficiency cores are excluded with `taskset`; this has no effect on a running Steam.

## Websites

Websites are shown by `sctoolbox-web`, which needs WebKitGTK 4.1. Without it the program offers the browser instead.

| Distribution | Package |
| --- | --- |
| Debian, Ubuntu | `libwebkit2gtk-4.1-0` |
| Fedora | `webkit2gtk4.1` |
| Arch | `webkit2gtk-4.1` |

Videos need GStreamer's plugins (`good`, `bad`, `libav`). If the window fails to start, it is tried once more with `WEBKIT_DISABLE_DMABUF_RENDERER=1`, which helps with some NVIDIA drivers. See [Websites](web.md).

## Features

- Available: localization, launcher localization, downloads, P4K, one-click diagnosis, game repair (shader cache, EAC files, starting the launcher), and plugins that only use the game folder, such as performance.
- Diagnosis also checks `vm.max_map_count ≥ 1048576` and a hard limit of open files ≥ 524288.
- Windows only: NVMe patch, EAC service installation, hosts acceleration.

Sources: [lug-helper](https://github.com/starcitizen-lug/lug-helper), [LUG wiki](https://github.com/starcitizen-lug/knowledge-base), [nix-citizen](https://github.com/LovingMelody/nix-citizen), [umu-launcher](https://github.com/Open-Wine-Components/umu-launcher), [rsilauncher Flatpak](https://github.com/mactan-sc/rsilauncher), [faugus-launcher](https://github.com/Faugus/faugus-launcher).
