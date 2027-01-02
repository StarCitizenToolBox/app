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
python3 scripts/checks.py window    # the test that needs a screen
python3 scripts/notices.py --check  # after a change of dependencies: a licence text for each
```

`.github/workflows/checks.yml` runs the same on Linux and Windows.

## Tests

`checks.py test` runs the programs with tests side by side, so each has to pass on a busy machine. Those about fractions of a second can't: they are in `QUIET` there and run alone afterwards. For all others:

- Wait for what should happen, with a generous end (20 seconds), instead of sleeping and looking once.
- That something does *not* happen counts only after what would have caused it is done: wait for its answer first, such as `denied`. Checked at once, it passes because nothing has run yet.
- An upper limit on time only tells working from stuck. Keep it far above the usual time and below what it guards against: 20 seconds where the fault would be a rest of 30.
- What a test does first can still count later: a press by the user holds for 5 seconds. Check what needs a clean state before it.
- A stand-in for the app does what the app does, no more: one that turned telemetry on again at each yes broke the connection the test was using.
- Nothing fixed that two tests could share: port 0, `tempfile`, a processor from those allowed.
- A test that fails now and then has a cause. Find it; don't run it again until it passes.
