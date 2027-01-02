# Plugins

English | [中文](plugins_zh.md)

Rules for the plugin host. Author documentation: [`StarCitizenToolBox/plugins`](https://github.com/StarCitizenToolBox/plugins). Files marked "(plugins)" are in that repository.

## Plugin types

Both types share the interface, package format and signatures.

| | Preinstalled | Downloadable |
|---|---|---|
| Source | Comes with the app; later updates from the repository | Installed from the Plugins page |
| Default entry | Installed list; with `places: ["home"]` also a card on the home page | Installed list |
| Navigation | With `places: ["tabs"]` from the start, removable; others are added by the user | Added by the user |
| Permissions | Agreed to with the app; an update that needs more asks | Listed and agreed to on installation |
| Turning off, removing | Possible. Home card and navigation entry stay greyed out and offer to turn on or install again, without a network. An update of the app does not bring a removed one back | Possible. Removing also removes the navigation entry |

`places` has no effect in downloadable plugins.

## Loading preinstalled plugins

- The `.sctplug` files are in `plugins/` beside the program, on Linux also in `../share/sctoolbox/plugins/`. The folder may be read-only; packages are neither copied nor unpacked.
- Signatures are checked at every start, as for downloaded packages.
- The newer of the bundled and the updated version is used. If the updated package is damaged or incompatible, the bundled one is used.
- `preinstalled.json` in the root lists them with version and SHA-512. Before packaging, run `node scripts/bundle.mjs --list <app>/preinstalled.json --to <folder>` (plugins):
  - `--update` takes the newest stable versions and writes them into the list;
  - `--beta`, for a beta of the app, takes the newest beta versions and ignores the versions in the list.
- A plugin for one system only goes into that system's package.
- For development, `SCTOOLBOX_BUNDLED` may point to `dist/` (plugins), also with unsigned folders. Debug builds only.

## Beta builds

- Builds are betas by default: all plugins follow the beta channel, and the choice of channel is hidden. A channel chosen earlier is kept for final versions.
- Only a final version (`--features stable`) or a beta started with `--stable` uses the stable channel and allows switching. See `crates/app/src/edition.rs`.

## Open and closed source

`source` in the manifest is `open` (default) or `closed`, and is signed with the package. Delivery: `.agents/skills/sctoolbox-plugin/references/closed.md` (plugins).

- Open source plugins are built from source by the CI. JavaScript plugins must be open: `closed` is refused if any script is not `.wasm`.
- For closed ones the author delivers `.wasm`. The CI checks only imports, size and SHA-256, then signs as usual.
- `closedReason` must give the reason in all five languages, otherwise the manifest is refused. It is shown as the author's reason. Authors also need an exemption from a maintainer; the PR check issues a reminder only.
- Installation shows a warning that must be confirmed with a checkbox. In a batch, closed plugins are listed first and by name, with one checkbox for all. An update from open to closed requires the same; updates of closed plugins do not.
- Cards, and the plugin's settings, mark closed source. Open plugins link to the source at the commit they were built from.
- Local plugins in developer mode show the mark only.
- Closed plugins cannot be preinstalled: preinstalled ones skip the dialog. `bundle.mjs` refuses them.

## Plugin selection on first use

- On first use, including an upgrade from v3, the guide has two steps: launcher and game folders, then plugins. Opened from the home page, it has the folder step only.
- Bundled plugins and those of the repository are listed; installed ones are selected. Offline, only bundled ones are available, with a retry.
- "Next" removes deselected plugins and installs or updates selected ones. After the download, one dialog lists the permissions of each plugin. Bundled plugins need no consent.
- After a failure the step stays open for a retry or a changed selection.

## Plugin list

- Cards have one size: screenshot, coloured icon, name, version, button; the install page adds a description. Three in a row at a width of 1280, more in wider windows.
- Pictures are `store/icon.svg` (or `.png`) and `store/screenshot.jpg` (or `.png`, 16:9, at least 1280×720) in the package. Both are required. Copies are in the version's release, so the install page and the guide need no package; they are cached in `plugins/pictures/`. Navigation and home page use the single-colour `icon` of the manifest.
- A click on the card opens the plugin. One that is turned off or cannot run is not clickable; the lower edge of the screenshot gives the reason.
- Other actions are in the "⋯" menu. New permissions, active phone access or overlay, a stopped background task and updates are shown on the screenshot's lower edge with a button, the most urgent only.
- The install page puts removed preinstalled plugins first; they can be restored offline.
- "Refresh" in the page's "⋯" menu reads plugins in development again and checks for updates.

## Page titles and closing

- Dialogs and full pages have a back arrow left of the title, drawn by the app. × belongs to the window's title bar only, never to a plugin's page.
- A plugin's `<dialog>` without `actions` gets a back arrow as well. Toasts use the word "Close".
- Full pages have no margin of their own; the plugin sets it (Performance uses 16 vertically, 24 horizontally).

## Plugins in development

- Developer mode, in the settings, loads unsigned plugins from a fixed folder, one subfolder each: `%APPDATA%\SCToolBox\plugins\dev` on Windows (Store edition: see [Editions](release.md#editions)), `~/.local/share/sctoolbox/plugins/dev` (or below `$XDG_DATA_HOME`) on Linux.
- `npm run dev -- <plugin>` (plugins) builds into that folder and watches for changes. Refresh the plugins page to load them; open pages restart.
- The first use, and every request for more permissions, needs consent, kept apart from that for the installed version.
- It replaces an installed plugin with the same `id` until the folder is gone or developer mode is off.
- Unreadable folders are listed with the reason.

## Navigation

- Plugin entries are below the divider. Drag to reorder, right-click to remove.
- `shell.askToPin()` opens a dialog of the app and is accepted only right after a press. After a refusal it is ignored until the next start.
- Full pages opened from the navigation are shown beside it.

## Running time

Each script (page, background task, overlay, phone server) has its own thread and sandbox, and cannot block the app's window.

| Script | May run | May compute at once |
|---|---|---|
| Page in front | No limit | No limit. After 1 second a notice with a stop button appears |
| Page that was left | 30 more minutes, then paused until the user returns; ended if still computing | No limit |
| Background task | 30 minutes per run | No limit, at a lower priority than the game |
| Overlay, phone server | While turned on | 2 seconds per turn, half the time on average |

- "Left" means another page or closed. An open window counts as in front, also when covered or minimized.
- A closed page ends at once if nothing is pending. Otherwise it finishes its work; the list shows it as running, with a stop button. Reopening returns to the same page. Turning off, removing, and quitting the app end it immediately.
- A page does not respond while it computes: heavy work belongs in `runWorker(id, data)`. Requests run in order, with at most 32 queued, and are exempt from the minimum of 30 seconds between runs.
- Memory limit: 64 MB per script. A background task that fails 3 times in a row no longer starts by itself.
- `game-log-changed` comes from a check of each installation's `Game.log` every 2 seconds.
- To stop JavaScript at any time, the engine in `vendor/psychoscript` is modified; see its README.

## Pixel canvas

With `createBitmap` / `create_bitmap` a plugin computes every pixel itself, for small games and simulations. Pixels go from the script's thread to the graphics card without redrawing the page; the card scales them, and other shapes are drawn on top. Code: `Live` in `crates/plugins/src/canvas.rs`, and `crates/app/src/plugins/picture.rs`. WebGL and WebGPU are not supported.

## Packages

A signed package is limited to 100 MB; modules have no separate limit.

- Signature: ML-DSA-87 and SLH-DSA-SHA2-256s, both required. Format: `crates/plugins/src/signing.rs`.
- Content: a plain tar with each file compressed by itself, above 1 MB in blocks of 1 MB, so parts can be read alone. Format: `crates/plugins/src/package.rs`; the writer `scripts/archive.mjs` (plugins) must match it.
- Loading reads the package once, checks signature and hash, and notes the SHA-256 of every 256 KB. Memory then holds only manifest, texts and file positions. Files are read from disk when needed and checked against those hashes; a changed file fails. Code: `checked.rs`.
- Nothing is unpacked to disk. Folders in development are unsigned and read into memory whole.
- Limits: 5,000 files, 400 MB unpacked, 8 MB for manifest and texts together; 10 MB each for the index and a store picture.
- `Package::asset` reads and unpacks: never call it on the window's thread. Use `asset_reader` for large files (1 MB at a time) and `drawing` for icons.
- Downloads go to `plugins/packages/<id>-<n>.part` (`download.rs`). There is no overall time limit; 30 seconds without data count as a broken connection, and the next try continues by Range. After 5 tries in a row without progress it fails. The file is renamed only after hash and signature hold. Leftovers are deleted at the next start at the latest.
- Modules are read and compiled on the script's thread, outside the computing limits. The last 4 compiled ones are kept, 64 MB at most.
- Scripts read their own `assets/` with `assets.bytes`, `assets.text`, `assets.json` and `assets.size`, without a permission. The app returns 1 MB at a time; the SDK joins the parts.

Measure: `cargo test --release -p sctoolbox-plugins --features testing --test large -- --ignored --nocapture`.

## Models, animated images and videos

Plugins can show 3D models, animated WebP and videos from their own `assets/`. Usage: `packages/api/src/ui.ts` and the skill's `references/ui.md` (plugins); example: `examples/showcase` (plugins). Files are checked by `npm run check` (`scripts/media.mjs`, plugins) and again when opened; the limits of both must match.

- **Model**, `<model asset>`: GLB, drawn by the software renderer of the P4K viewer (`crates/model`). `Model::of_own` reads files of authors, `of_glb` only the game's. One is read at a time, on its own thread. Limits: 2 million triangles; textures of 4096 a side and 32 megapixels together; 256 MB of memory for a page's models. Not supported: Draco, meshopt, KTX2, animation, metalness and roughness, vertex colours.
- **Animated image**, `<image asset>`: WebP. Above 8 MB decoded, frames are decoded as needed, two at most kept. It stops out of sight, and stays on the first frame when the system asks for less motion. GIF is not supported; the check and the log give the command to convert it.
- **Video**, `<video asset>`: MP4 with H.264, optionally AAC. Code: `crates/video` and `crates/app/src/plugins/film.rs`.

Videos are decoded by the system. The app neither contains nor downloads H.264 code:

| System | Decoder | If missing |
|---|---|---|
| Windows | Media Foundation, through rune's `Player`; on the graphics card if possible | Windows N needs the Media Feature Pack |
| Linux | libavcodec of FFmpeg 4 to 9, loaded by name at the first video | Install FFmpeg libraries with H.264. Fedora's own lack it |

- Without a decoder a notice covers the video and its `poster`, and `onError` gets `problem: "decoder"`; a bad file gives `"file"`.
- The library is loaded from the system's folders only, never the current one. `Movie::read` checks a file before the decoder gets it.
- Limits: 1920×1080 in either orientation, 60 frames a second, one hour, H.264 level 4.2, 8-bit 4:2:0, progressive; sound AAC-LC, stereo, 48 kHz.
- At most two play at a time across all pages; the latest take precedence. Videos out of sight pause; on Linux the decoder is released after 5 idle seconds. Late frames are dropped.
- Muted by default; sound needs `sound.play`.

Measure: `cargo run --release -p sctoolbox-video --example measure <file> <seconds>`.

## Interface versions

`APIS` in `crates/plugins/src/manifest.rs` lists the supported interfaces, one per major version. Rules: `docs/versions.md` (plugins).

- `api` is read first. If it is not supported, nothing else is read, so unknown fields of newer manifests do not count as damage.
- Unreadable entries of the index are skipped.
- The index of each channel has a fixed address: release `index-stable` or `index-beta`, file `index.sctindex`. It is missing briefly while it is replaced, so a 404 is retried after 3 seconds.
- Each plugin version has a release `<id>-<version>` (signed again with another key: `<id>-<version>_<key>`) with `<id>.sctplug`, icon and screenshot. The index names each file with its release and SHA-512; an entry that points to another release invalidates the whole index.
- After a new major version the old one is supported for at least a year, translated by its `runtime.js`.

## Overlays

A plugin may have a second page over the game (`overlay` in the manifest, permission `overlay.show`). Code: `crates/plugins/src/store/overlay.rs` (state, messages), `crates/app/src/plugins/overlay.rs` (window); example: `examples/overlay` (plugins).

- All overlays share one window: transparent, never takes clicks or focus, and follows the client area of the game's window. It has its own `Main`, so the main window is not redrawn.
- It is shown only while the game is in front, and hidden when empty. With `recordable` it stays, for recording programs to choose by its title `SCToolBox - Overlay`.
- It must first be turned on by a press; afterwards it starts with the app. The plugin list shows active overlays and can turn them off. After an error it does not restart by itself.
- The game's window is recognized by title and class only; its process is not opened.

| Environment | |
|---|---|
| Windows, windowed or borderless | Works. Exclusive fullscreen cannot be covered |
| Wayland with layer-shell (KDE, Sway, Hyprland and others) | Works. The game runs in Xwayland; positions are converted by the screen's scale |
| Wayland, GNOME | No layer-shell; an Xwayland window is used |
| X11 | Needs compositing. Without it nothing is shown, and the plugin gets the reason |

## Phone pages

A plugin may offer a web page to phones and tablets in the local network (`server` in the manifest, permission `server.listen`). The page is in `web/` of the package; the script `server.js` runs alongside and exchanges messages with it. Code: `crates/plugins/src/server*` (HTTP, pairing, connections), `crates/plugins/src/store/server.rs` (state), `crates/app/src/plugins/server.rs` (dialogs); example: `examples/server` (plugins).

- The app handles network, port, pairing and devices. The plugin receives messages only: no codes, tokens or HTTP requests.
- Access is turned on by the user each time, or set to start with the app. With `telemetry.read`, telemetry needs separate consent; without it the whole plugin receives none while access is on.
- While it is on, the title bar shows a sign, and the plugin's card has "Devices" and "Turn off". Settings and devices are in `plugins.json` and go with the plugin. Updating the plugin turns access off.
- Game actions from phones are off by default. With `telemetry.act` they are turned on separately, see [Game actions](#game-actions).

Encryption:

- Pages are served over HTTPS only, which also gives phones interfaces such as Wake Lock. The app makes the certificate when access is first turned on, one for all plugins. It is stored with its key in `certificate.json` in the plugins folder (0600 on Linux); the key never leaves the computer. Code: `server/certificate.rs`.
- It is a self-signed server certificate, not a CA, and is not installed on phones. Browsers therefore warn. Chrome keeps the exception for a week; Safari's period is undocumented.
- It names the computer's local addresses and is valid for 820 days (Apple's maximum is 825). It is replaced when less than 60 days are left at turning on, when addresses change (earlier ones are kept), or by hand in the devices dialog.
- HTTP on the same port serves only the app's landing page, which explains the warning and links to HTTPS: no plugin content, pairing or cookies. The QR code and the displayed address point to it. Code: `server/landing.*`.
- HSTS is not sent: it would remove the browser's option to continue.

Connection:

- `connect` tries a WebSocket first. Where the browser refuses it for a self-signed certificate (Safari, WebKit bug 145819), it receives through an endless answer to `POST /~/stream` and sends with `POST /~/say/<number>`. Messages, limits and close reasons are the same. Code: `server/stream.rs`, and `packages/api/src/phone.ts` (plugins).

Pairing:

- By a QR code with a one-time secret after the `#`, which is never sent to the landing page's server, or by six digits. Valid for five minutes and one device; one try per second and address; five wrong tries void the code and tell the user.
- Afterwards a cookie per plugin (Secure, HttpOnly, SameSite=Lax) identifies the device; only its hash is stored. Lax, because browsers treat the step from the HTTP page to HTTPS as cross-site; requests that change something also have their Origin checked. Devices unused for 90 days are deleted.
- A change of address requires pairing again.

Limits:

| | |
|---|---|
| Servers | 4 at once, each on one address of the chosen network |
| Connections | 32 per server, 12 per address, 64 in all; page to script: 16 per server, 4 per device |
| Devices | 16 per plugin |
| Messages from phones | 16 KB each, 30 a second |
| Messages to phones | 256 KB each; 64 or 1 MB waiting per connection, 8 MB in all. Beyond that the connection is closed, and the page connects again |

Known issues:

- A self-signed certificate does not prove identity. An impostor in the same network causes the same warning and can be told apart only by the SHA-256 fingerprint in the devices dialog. Use trusted networks only.
- Service workers are not available after the warning, so pages do not work offline.
- Browsers inside other apps, such as WeChat's scanner, may lack the option to continue; the landing page refers to the system's browser.
- Tested in Chromium 158 and WebKitGTK 2.54, not on real phones. Open: whether Safari opens the WebSocket after the warning, whether streamed data arrives in time, and the button names of each system version.
- Windows' firewall may ask at the first start. Refusing or closing that prompt leaves a blocking rule, and the prompt does not return; without administrator rights access is always blocked. The app and the installer do not change the firewall. The dialog explains this, and repeats it after a minute without a device.
- Whether Windows treats the network as public is not checked.
- Pages are made for Safari 15, Chrome 90 and later. With IPv6 the WebSocket depends on `'self'` in the content security policy, which older Safari may not support; the stream is used instead. IPv4 is preferred.

Measured (release, encrypted, 1.5 KB from script to phone): with one connection about 77 µs in TypeScript and 66 µs in Rust, with four 108 µs and 83 µs. `cargo test --release -p sctoolbox-plugins --features testing --test measured servers -- --ignored --nocapture`.

## Game actions

Only `TriggerGameAction` of the official telemetry SDK is used. Keys are never simulated, not even as a fallback: the SDK's terms (LICENSE, section 4) allow only documented commands that the player deliberately initiates. The game carries them out itself, independently of focus, Wayland and administrator rights.

- `telemetry.act` must list every action in `actions`; the user sees them by purpose. Others are refused (`denied`).
- Consent is separate from reading telemetry. The app then writes `server.game.telemetry.trigger.actions.enabled = 1` to `user.cfg`, effective after a restart of the game. Turning actions or telemetry off removes the line. Code: `crates/telemetry/src/setup.rs`.
- One press, one action. In the app a press counts; from a phone one received message, valid for 2 seconds and only while that phone is connected (`tap` in `server/socket.rs`). Without a phone the server script cannot trigger anything.
- Three conditions apply: the app's setting for game actions, the plugin's setting for phones, and the game's own list. To exclude a single device, remove it.
- The game decides its list: 191 in 5.0.205, without firing, steering and throttle. `available` in `telemetry.actions()` shows whether the running game offers an action.
- Holding (`holdMs`) lasts at most 10 seconds. The game releases it, also when the connection breaks.

Tested with the SDK's stand-in server. To be confirmed in the game: that the list appears after the setting and a restart; the result of each action by ship and seat (doors of some ships are reported to return `FAILED`); `FILTERED` in menus and cutscenes; release on leaving the seat or losing the connection.

## Hotkeys in the game

`listen("hotkey", …)` hears only the combinations named in the manifest, and only while the game is in front.

- Windows: the game blocks system hotkeys, so the state of these keys is read instead. The game still receives them. It does not work if the game runs as administrator and the app does not.
- Linux: the desktop's global shortcuts; the game does not receive the keys. Wayland desktops may ask once. Avoid `Ctrl+Alt+F1`–`F12`, which usually switch terminals.

## v3 features in v4

| v3 | v4 |
|---|---|
| Home page: news, server status, holidays, websites | App; more websites in `navigation` (preinstalled) |
| Localization with vehicle sorting, community input method | App |
| RSI Launcher localization and download enhancement | App |
| Downloads, P4K mirror download and repair | App |
| One-click diagnosis | `game-doctor` (preinstalled) |
| Performance optimization | `performance` (preinstalled) |
| P4K viewer, DCB viewer | `p4k-viewer` |
| Keybindings | `keybindings` (preinstalled) |
| Log analyzer, yearly report | `log-analyzer` (preinstalled), `yearly-report` |
| System information, hosts acceleration, graphics renderer, photography mode | `system-info`, `hosts-booster` (Windows), `graphics-renderer` (all preinstalled), `photography` |
| Shader cache, EasyAntiCheat, launcher as administrator, NVMe patch | `game-repair` (preinstalled) |
| Website translation in the built-in browser | **None.** Websites open in the system's browser; the home page links to the browser extension |

Website translation needs an embedded browser and a design of its own. Until that is decided, no plugin permission is added for it.
