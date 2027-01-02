# Administrator rights

English | [中文](elevation_zh.md)

v4 starts without administrator rights and shows one UAC prompt when a feature needs them. This document covers the Microsoft Store package (MSIX), the installer edition, and `crates/elevate`.

Sources, as of January 2027: **[docs]** Microsoft documentation; **[reply]** Microsoft's external support on Q&A, not documentation; **[tested]** results reported by other projects; **[inferred]** own conclusion. Nothing has been tested on real Windows yet.

## Conclusions

1. Dropping `requireAdministrator` does not stand in the way of the Store and fits its rules better.
2. Elevating on demand from the Store package (`ShellExecuteEx` with `runas` on the own executable) very likely works. A published app does it with `runFullTrust` only, without `allowElevation`. No documentation guarantees it.
3. Certification is uncertain. The documentation excludes apps that need elevation for any functionality, yet v3 was published with `allowElevation`, as were similar apps.
4. Recommendation: declare `allowElevation` in the first submission with a new reason, and sideload a package without it in parallel. If that works, the capability can be dropped after a rejection. The switch `allow_elevation` in `packaging/windows/store.toml` is currently `false`; see [Open decisions](#open-decisions).

## Store package (MSIX)

### `allowElevation`

- [docs] A restricted capability for desktop apps of "Microsoft partners or enterprises" that depend on elevation, at launch or later. The Store approves it by strict criteria; sideloading needs no approval. [Capability declarations](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/app-capability-declarations)
- [docs] The Store does not accept apps that need elevation for any functionality. [Preparing to package](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-prepare)
- [reply] Required with `requireAdministrator` in the executable's manifest; forced elevation is unlikely to be approved. [Q&A 5907620](https://learn.microsoft.com/en-us/answers/questions/5907620/run-msix-packaged-app-as-admin)
- [reply] Also to be declared for a helper elevated on demand, and explained in the certification notes. [Q&A 5944062](https://learn.microsoft.com/en-gb/answers/questions/5944062/msix-win32-app-reading-raw-c-mft-only-when-run-as)
- [tested] Contradicts the previous reply: Symlinker was refused `allowElevation`, then used `runas` on its own executable with `runFullTrust` only. UAC works, and that version is in the Store. [Symlinker #44](https://github.com/amd989/Symlinker/pull/44)

### Targets of `runas` without `requireAdministrator`

| Target | Result | Evidence |
|---|---|---|
| Own executable in the package, by path | Works | [tested] Symlinker |
| The same by execution alias | Works; keeps the package identity and writes the real HKLM | [tested] [PowerToys branch](https://github.com/crutkas/autoUpgradeAttempt/pull/23), without `allowElevation` |
| Another executable in the package | Works | [tested] `elevate-shim.exe` of [Windows Terminal](https://github.com/microsoft/terminal), signed by Microsoft and so of limited value as evidence |
| Executables outside the package, system tools | Should work, as an ordinary `ShellExecute` | [inferred] |

Comments in several projects claim that `runas` is blocked without `allowElevation`; none shows a test.

### The elevated process

- **Package identity**: kept through an execution alias [tested], possibly missing by path. The helper works with either [inferred]. The app currently starts it by path; `Elevator::execution_alias` is available.
- **Runtime libraries**: started by path, DLLs of framework packages are not found; a clean system lacks `vcruntime140.dll` [[tested](https://github.com/microsoft/terminal/issues/14501)]. `scripts/package.py` therefore places the Visual C++ runtime beside the executable.
- **Files** [[docs](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-behind-the-scenes)]: new files in AppData go to the app's private folder; outside the package (hosts, game folder) only access rights count; the package itself is read-only.
- **Registry** [docs, same page]: HKCU writes go to a private copy invisible to other programs; HKLM writes outside the package depend on access rights only.
- **Another administrator's password**: the helper then runs under that account, with its HKCU and AppData. With [administrator protection](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/administrator-protection/) of Windows 11 (off by default) this applies to everyone [docs]. The helper therefore **never touches any location of the current user**. Elevation by standard users in packaged apps has [failed before](https://github.com/microsoft/WindowsAppSDK/issues/2371) and needs testing.

### Updating the published app

- [docs] Once approved, a capability needs no new request unless another is added. Without approval the submission fails and can be repeated without it. [Submission options](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/manage-submission-options)
- [inferred] Neither dropping `requireAdministrator` nor the capability affects updates for existing users. A dropped capability needs a new approval, which others were repeatedly refused (Symlinker; [arbol #10](https://github.com/tokitaari/arbol/issues/10)). This is the main reason to keep it at first.
- [inferred] Settings of v3 run with another administrator's password are in that account; v4 does not find them.

### Manifest

`packaging/windows/AppxManifest.xml`, filled in by `scripts/package.py` from `store.toml`: `runFullTrust`, `allowElevation` only when switched on, and the execution alias `SCToolBox.exe`. Identity and publisher must match the published app, and the version must be above 3.x. The executable's own manifest, in all editions, requests `asInvoker`.

### Partner Center

1. After uploading a package with `allowElevation`, give the reason under **Submission options**:

   > SCToolBox starts and runs without administrator rights. A few optional features change machine-wide settings or files that only administrators can write: RSI host entries in the hosts file, one fixed stornvme registry value that lets the game run on some NVMe drives, the game's own Easy Anti-Cheat setup, and game folders the user has no write access to. Only when the user chooses such a feature, the app explains what will change and starts its own executable through the standard UAC prompt. That process can only perform a fixed list of operations, validates every parameter itself, cannot run arbitrary commands or write arbitrary files or registry values, and exits when done. No service, driver, scheduled task or background process is installed. Declining the prompt leaves everything else working. Earlier versions required elevation at launch; this version removes that.

   Add the other operations of [`crates/elevate`](#crateselevate) before submitting: starting the RSI Launcher as administrator and changing one script in its `app.asar`.
2. Under **Notes for certification**, give the steps that trigger elevation, and how to test without the game (the hosts feature does not need it).
3. Questions in advance: reportapp@microsoft.com ([reply]).
4. If certification fails because of the capability, submit again without it, provided the tests below have passed.

[Store policy](https://learn.microsoft.com/en-us/windows/apps/publish/store-policies) 10.2.8 requires consent before system settings are changed: the interface must state the change before the UAC prompt.

### Rejected alternatives

| Alternative | Reason |
|---|---|
| COM elevation moniker | [docs] The class must be [registered in HKLM](https://learn.microsoft.com/en-us/windows/win32/com/the-com-elevation-moniker), which MSIX cannot do; [tested] it fails in packaged apps [even with the capability](https://github.com/microsoft/WindowsAppSDK/issues/3092) |
| Packaged service (`packagedServices`, `localSystemServices`) | [docs] Rarely approved; leaves a SYSTEM process running |
| Scheduled task with highest privileges | Needs elevation to create; any program of the user could then start it without a prompt, bypassing UAC [inferred] |
| Separate small executable | No evidence that MSIX needs it; one more file to sign and update |

## Installer edition

- Elevation on demand has no further restrictions. UAC shows the publisher of the code signature, or "Unknown publisher" without one.
- In a folder the user can write, malware can replace the executable before the user accepts UAC. `packaging/windows/setup.iss` installs to Program Files and requires administrator rights. The executables are not signed yet.
- Updates: an installer that needs an administrator fails with error 740 under `CreateProcess`, so `start_program` uses `ShellExecute`.

## Write access to RSI folders

RSI publishes nothing on this. Findings from an installed launcher (files of December 2026):

- The launcher runs `asInvoker`. When it creates a library, it runs `LauncherSupport.exe create-directory` / `fix-permission` elevated, and **ignores failures**. The rights granted could not be determined.
- **Game folder**: new installations are usually writable, even in Program Files; old, copied or failed ones may not be [inferred].
- **Launcher folder** (`resources\app.asar`): no such handling found; treated as not writable.

Files are therefore first written directly, and **after a failed write once more with elevation**, whatever the folder or error. Exceptions, where rights do not help (`rights_may_help`): full disk, exceeded quota, damaged file, missing launcher file. Opening a whole folder (`GrantGameAccess`) is offered only after "access denied". If UAC is declined, the error of the first attempt is shown, without another prompt.

## Features of v3

v3 required administrator rights for the whole program. The code is in the branch `legacy`.

| Feature | Administrator | v4 |
|---|---|---|
| Hosts file, write | **Yes** | `SetHosts` |
| Hosts file, show | No | Shown in the file manager |
| NVMe patch, write / remove | **Yes** | `SetNvmeSectorSize` |
| NVMe patch, check; sector size | No | Read directly |
| EAC registration | **Yes** | `InstallAntiCheat` |
| EAC mark in HKCU | No | Written by the app. In the Store package it goes to a private copy the launcher does not see |
| EAC reinstall: files in `%appdata%` and the game | Depends on access | Deleted directly; after "access denied" `GrantGameAccess`, then again |
| RSI Launcher as administrator, with processor selection and high priority | **Yes** | `LaunchRsiLauncher`; closes a running launcher once UAC is accepted |
| RSI Launcher enhancement (`app.asar`) | Usually | Direct, then `PatchRsiLauncher` / `RestoreRsiLauncher` |
| Localization, `USER.cfg`, `system.cfg`, performance settings, keybindings, `attributes.xml` | Depends on access | Direct, then `ChangeGameFiles` |
| P4K download into the game folder | Depends on access | Direct; after "access denied" `GrantGameAccess`, then again |
| Diagnosis: missing channel folder | Depends on access | Created directly, without elevation |
| Shader cache, settings, logs, downloads | No | Direct |
| Desktop shortcut, hardware information | No | Direct |
| Update | Depends on the installer | `ShellExecute` |
| Input method hotkey, simulated input | No, unless the game runs as administrator | Direct |

Side effects of v3's elevation that no longer apply:

- Files could not be dragged in from Explorer: programs without elevation cannot drop onto elevated ones. [[docs](https://learn.microsoft.com/en-us/windows/win32/com/the-com-elevation-moniker)]
- Mapped network drives were not visible, and programs it opened may have inherited administrator rights [inferred].
- With another administrator's password, settings went to that account.

New restriction: hotkeys and simulated input have no effect on a game that runs as administrator. Starting the launcher as administrator is therefore for troubleshooting only.

## `crates/elevate`

```rust
// First line of main
if let Some(code) = sctoolbox_elevate::helper_main() {
    std::process::exit(code);
}

let elevator = Elevator::default().owner(hwnd).execution_alias("SCToolBox.exe"); // both optional
// One UAC prompt per batch. Blocks: not on the UI thread.
match elevator.run(&[Operation::SetNvmeSectorSize { enabled: true }]) {
    Ok(done) => {}
    Err(Error::Cancelled) => {} // declined: not an error
    Err(error) => {}
}

// Direct first, then elevated (see `rights_may_help`)
let changes = [FileChange::Write { path: "user.cfg".into(), text }];
write_game_files(&elevator, &live, &changes)?;
```

| Operation | Limits |
|---|---|
| `SetHosts` | 4 fixed domains with public IPs; changes only lines marked `#StarCitizenToolBox` |
| `SetNvmeSectorSize` | One fixed registry value |
| `ChangeGameFiles` | A folder with `Data.p4k` and `Bin64\StarCitizen.exe`; only `user.cfg`, `data/system.cfg`, `data/Localization/**/*.ini`, `user/**/*.xml` |
| `GrantGameAccess` | As above, and the real path must be directly in a folder named `StarCitizen`; gives Users "Modify"; skips links and hard-linked files |
| `InstallAntiCheat` | The game's own setup, signed by EasyAntiCheat Oy; the helper reads the product ID itself |
| `LaunchRsiLauncher` | Fixed file name, signed by Roberts Space Industries LLC |
| `PatchRsiLauncher` | As above; replaces only the script of the launcher's page in `resources\app.asar`, located by the helper itself; the page's hash must match the request |
| `RestoreRsiLauncher` | As above; restores the original script kept in `app.asar`; accepts no content |

A request has at most 16 operations and 48 MB of text, `ChangeGameFiles` at most 256 files.

The helper is the same executable with `--sctoolbox-elevated <pipe> <process id>` and ends after one batch. Requests go through a single-instance named pipe with a random name, never to disk. The app checks that the other end is the process it started; the helper checks process ID, session and executable path, and validates all parameters again. Folders are held by handle and links refused. Files are replaced, never written through, so hard links cannot lead elsewhere.

**Not prevented**: malware already running as the user can inject itself into the app and have the user accept UAC. It can then do only what the table allows:

- `InstallAntiCheat` and `LaunchRsiLauncher` start signed programs from folders the user can write. The signature does not cover DLLs beside them or `app.asar`, so foreign code may run. Requesting UAC for these programs directly has the same effect.
- The **script of `PatchRsiLauncher` cannot be verified**: the enhancement data is unsigned, and the helper checks only size and mark. Malware can place its own script in the launcher's page, not in the main process or other files. It runs with the launcher's rights, which exceed those of the malware only if the launcher runs as administrator or the computer has other users.

After a change of a vendor's certificate name, the operations that check signatures return `Unsigned`; update `src/windows/signature.rs`.

## Tests

Done: unit tests of the validation on Linux; `cargo check` and clippy for the MSVC target; on **Wine 11**, built with mingw, tests of files, junctions, hard links, access rights, hosts, registry, pipe and real vendor signatures, and the full exchange between app and helper. Wine has no real UAC, integrity levels or MSIX. EAC setup and launcher start have not been run for real.

To do on Windows, with `cargo build -p sctoolbox-elevate --example elevate` (usage at the top of the file):

| | Plain exe | MSIX sideloaded **without** `allowElevation` | MSIX with |
|---|---|---|---|
| Administrator: accept / decline UAC | ☐ | ☐ | ☐ |
| Standard user with another account's password | ☐ | ☐ | ☐ |
| Windows 11 administrator protection on | ☐ | ☐ | ☐ |
| Clean system without the VC runtime (Windows 10, 11) | ☐ | ☐ | ☐ |
| Execution alias on / off in the system settings | – | ☐ | ☐ |
| Each operation once, with real EAC and launcher | ☐ | ☐ | – |
| Update of the Store edition from 3.x to 4.0 | – | – | ☐ |

## Open decisions

1. `allowElevation` in the first submission: recommended, currently off.
2. A code signing certificate: recommended.
3. `GrantGameAccess` gives Users "Modify", so every user of the computer can change the game (v3 gave "Full control"). Granting only the current user would need repeated consent on shared computers.
4. Signing the data of `RSILauncherEnhance` and verifying it in the helper: recommended. Elevation for the enhancement itself is decided and ships with the final version.
