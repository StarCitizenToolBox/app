# Releasing v4

English | [中文](release_zh.md)

The CI checks and packages. It does not sign, upload or publish; the steps below are manual.

## Before the first release

Once, in this order:

1. **Check the "Checks" workflow.** It runs on Linux and Windows for every push to `main` and every pull request. Failed crates and tests are named on the run's page.
2. **Build packages.** "Windows Nightly Build" and "Linux Nightly Build" run daily and by hand. Without "A final version for users" they build a beta.
3. **Test on Windows.** Install `V<version>_SETUP.exe` from `windows-packages` over v3, then run the [elevation tests](elevation.md#tests). For the Store package see [Microsoft Store](#microsoft-store).
4. **Set branch rules and teams of the plugins repository**: `docs/maintain.md` in `StarCitizenToolBox/plugins`. The repository and its environments `beta` and `stable` exist.
5. **Store the signing keys.** The public keys `beta-2027` and `stable-2027` are in `crates/plugins/keys.json`, the private ones in the environments of the plugins repository. Keep one copy of the private keys offline and delete them from the computer.
6. **Publish the first stable plugins** (not needed for betas): merge `main` into `stable` in the plugins repository and wait for the release workflow.
7. **Fix the versions of the preinstalled plugins.** `preinstalled.json` lists the IDs. In the plugins repository run:

   ```sh
   node scripts/bundle.mjs --list <this repository>/preinstalled.json --to <temporary folder> --update
   ```

   This writes versions and hashes into `preinstalled.json`; commit the file. Until then only betas can be packaged, with the newest beta plugins.

## Editions

| | MSE | DEV |
|---|---|---|
| Given out by | Microsoft Store | Installer, portable edition, Linux package |
| Title and shortcuts | SC汉化盒子 | SC汉化盒子 DEV |
| Data | `%LOCALAPPDATA%\Packages\<package>\LocalState\SCToolBox` | `%APPDATA%\SCToolBox`; Linux `~/.local/share/sctoolbox` |
| Update | `MSE_*` in `version.json`, opens the Store | `lastVersion`, runs the installer; Linux opens GitHub Releases |
| User-Agent | `SCToolBox/<version>` | `SCToolBox/<version> DEV` |

Both contain the same program, which detects the package at run time (`crates/core/src/edition.rs`); there is no build flag as in v3. MSE and DEV can be installed and run side by side. Each takes over the v3 settings of its own edition first. Edition and channel are independent: a beta or final version exists in both.

## Every release

**Keep the order**: changing `version.json` notifies all users, so it comes last.

1. To update the preinstalled plugins, run `bundle.mjs --update` again.
2. Raise the version:
   - `version` in the root `Cargo.toml`, such as `4.0.0`; between releases it ends in `-beta.<number>`;
   - `CODE` in `crates/app/src/update.rs`, by 1. v3 ended at 88, v4 starts at 89.
3. Push and wait for "Checks".
4. Run both nightly workflows by hand with **"A final version for users"**, which selects the stable channel. They fail without preinstalled plugins or public keys, or if the version has a suffix such as `-beta`.
5. Download the artifacts, compare `SHA256SUMS.txt`, then install and start the app on a clean Windows:

   | Artifact | File | Use |
   |---|---|---|
   | `windows-packages` | `V<version>_SETUP.exe` | Installer, replaces v3 |
   | | `SCToolBox_<version>_windows_x64.zip` | Portable edition |
   | | `SCToolBox_<version>_store.msix` | For Partner Center, see [Microsoft Store](#microsoft-store) |
   | `linux` | `SCToolBox_<version>_linux_x64.tar.gz` | Linux, glibc 2.39 (Ubuntu 24.04) or later |
   | `windows` | The program's folder | For tests |

6. With a code signing certificate, sign now and compute `SHA256SUMS.txt` again.
7. Upload the files to the download sites. **The Linux package must be on [GitHub Releases](https://github.com/StarCitizenToolBox/app/releases)**, the page the update button opens on Linux.
8. Create a release in `SCToolBox/Release` on the git site:
   - The tag must be `V<version>`, such as `V4.0.0`; the app reads the release notes by this name.
   - The text has the release notes and download links.
   - **`V<version>_SETUP.exe` must be attached.** v3 and v4 look for an attachment ending in `SETUP.exe` and run it with `/SILENT`; without it installed editions cannot update.
9. Open the release page and test a download.
10. **Last**, change `sc_doctor/version.json` in `SCToolBox/Api`:

    | Field | Value | Read by |
    |---|---|---|
    | `lastVersion` | `V4.0.0` | v3 and v4 |
    | `lastVersionCode` | `89` | v3 only, to detect a new version |
    | `minVersionCode` | Lower versions must update; normally unchanged | v3 and v4 |
    | `MSE_*` | The same for the Store edition, **only once the Store has published it** | Store edition |

Never enter a beta in `version.json`. Betas of v4 are notified of the final version.

If a serious fault is found, restore the previous `version.json`: notifications stop at once. Updated users are not rolled back and need a higher version.

## Microsoft Store

1. In Partner Center, open the app (`9NF3SWFWNKL1`), create a submission and upload the `.msix`. It is unsigned; the Store signs it.
2. Name, publisher and application ID in `packaging/windows/store.toml` are those of v3, so it installs as an update. Do not change them.
3. The Store requires 0 as the fourth part of the version (`4.0.0.0`) and a higher version each time. `4.0.0-beta.1` also becomes `4.0.0.0`: **never upload a beta**.
4. `allowElevation` is off. To declare it, set `allow_elevation = true` in `store.toml` and give the reason described in [elevation.md](elevation.md#partner-center).
5. Only `zh-cn` is declared, as in v3. Each further language needs an entry in `languages` in `store.toml` and a listing in Partner Center.

**Sideloading** needs no certificate: enable Windows' developer mode, unpack with `makeappx unpack /p <file>.msix /d <folder>`, then run `Add-AppxPackage -Register <folder>\AppxManifest.xml`. Uninstall the Store edition first; it is the same app.

## Installer edition

`packaging/windows/setup.iss` (Inno Setup) keeps v3's AppId (`9702FDC1-619A-4A3B-9C3A-0F2F6F3A4AC5`), folder, shortcuts and file name, and so replaces v3 in place.

- v3's program files are deleted by name; other files in the folder stay.
- The program is now `SCToolBox.exe` instead of `starcitizen_doctor.exe`. Desktop and Start menu shortcuts are updated; **v3's icon pinned to the taskbar stops working** and must be pinned again.
- v3 runs the installer as administrator, so the first start of v4 after an automatic update may still have those rights, until the next start.
- v4 downloads the attachment ending in `SETUP.exe` and runs it with `/SILENT` after the UAC prompt. An https link in the release text whose label ends in `_SETUP.exe` is tried first, then the attachment. Both must be the same file: a different size is refused. No signature is checked.
- Only the installer edition updates itself. The portable edition opens the release page, the Store edition the Store, and Linux [GitHub Releases](https://github.com/StarCitizenToolBox/app/releases).

No file is code-signed: SmartScreen may warn at the first start, and UAC shows "Unknown publisher".

## Open decisions

1. `allowElevation` in the first Store submission.
2. A code signing certificate.
3. Publishing the portable edition. The CI builds it; v3 had none.

## CI files

| File | Purpose |
|---|---|
| `.github/workflows/checks.yml` | Format, third-party notices, script tests; clippy and tests crate by crate |
| `.github/workflows/windows_nightly.yml`, `linux_nightly.yml` | Packages. File names are used by the badges in the READMEs |
| `.github/actions/setup/action.yml` | Versions of Rust, protoc and others, set only here |
| `scripts/checks.py` | Checks crate by crate with a summary of failures; also runs locally |
| `scripts/package.py` | Packages. On Windows it checks every DLL the program needs and names missing ones |
| `scripts/fetch.py` | External files for the build, pinned by SHA-256 |
| `packaging/` | Store manifest, pictures, installer script, Linux desktop file |

- Checks and packages are built on runners of our own, which keep their build cache on disk and clean it after each job. Pull requests from forks run on GitHub's runners, where nothing writes a cache.
- Third-party actions are pinned to commits; Dependabot proposes updates monthly. rune is pinned to a commit and updated by hand.
