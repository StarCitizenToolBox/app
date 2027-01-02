# AGENTS.md

This file provides guidance to coding agents when working with code in this repository.

StarCitizenToolBox ("SC汉化盒子") is a desktop app for Star Citizen players: game localization, downloads, P4K archives, and plugins for everything else. Native, in Rust, drawn with [rune](https://github.com/anomalyco/rune). Windows first, Linux too. In the Microsoft Store as MSIX.

The Flutter app (v3) is in the branch `legacy`. Read it there to see how something worked: `git show legacy:lib/app.dart`.

- `crates/app` is the program; `crates/ui` its look, widgets and texts; `crates/core` what it does without a window; `crates/plugins` the host for plugins. The others hold one matter each. Every crate's `lib.rs` says what it is for.
- Plugins live in their own repository, `StarCitizenToolBox/plugins`.
- Texts are in `crates/ui/locales/*.json`, under keys that say what they are for, never the text itself. A new one goes into all five files; code reads it as `t::group::name()`. Unused texts fail a test.
- No administrator rights by default: when a write is denied, `crates/elevate` asks for them once.
- `vendor/` holds other projects' code. What we changed in it is in each README.
- Commit messages are `action(module): message`, such as `fix(downloads): keep a paused one paused`; names of workflows, jobs and steps are in English.
- `docs/v4/`: pictures of v3 to compare with (`baseline/`), `plugins.md`, `elevation.md`, `linux.md`, `web.md`, and `release.md` for how a version is published.
- Documents are in English, each with a Chinese `<name>_zh.md` beside it; change both together. Copy is short and professional, without "you" / "你": see `crates/ui/locales`.

On NixOS run these inside `nix develop`:

```bash
cargo run -p sctoolbox
cargo run -p sctoolbox -- --snap page.png --scene home --settle   # a page with made-up data, without a window
cargo fmt --check
python3 scripts/checks.py clippy    # crate by crate, as in the CI; or name some
python3 scripts/checks.py test
python3 scripts/notices.py --check  # after a change of dependencies: a licence text for each
```

`.github/workflows/checks.yml` runs the same on Linux and Windows.
