# Mister Download Manager's download engines

`crates/engine` (`mdm-engine`, files over HTTP) and `crates/torrent` (`mdm-torrent`, BitTorrent on librqbit) from
<https://github.com/anefzaoui/misterdownloadmanager>, v0.6.1, commit `272401706e27c844c57601851146366d89f185cf`.
GPL-3.0-or-later: see `LICENSE` and `ATTRIBUTION.md`.

They are copied because the repository is 2.4 GB, which Cargo would fetch whole.

* The Rust sources are upstream's, unchanged.
* Left out: every other crate of its workspace (the app, its command line, the browser extensions), the `tests`,
  `examples`, `benches` and `fuzz` folders, and the `[dev-dependencies]`. The unit tests inside the sources need those and
  don't build here.
* `Cargo.toml` here is a workspace of its own with what the two crates inherit from upstream's. The tool box's
  workspace excludes `vendor`.
* `mdm-engine`'s `browser-connection` feature (a BoringSSL build) stays off.

## librqbit

The crates are written against upstream's librqbit, <https://github.com/anefzaoui/rqbit>, commit
`8b3065ba84a4b19f9e2d626a4e3f3795df5547a0`, and librqbit-utp `06e1c53c8df6edb2830d6aab64a6d4bed8479908`. The root
`Cargo.toml` puts our fork of it in place under `[patch.crates-io]`: the branch `v4` of
<https://github.com/StarCitizenToolBox/rqbit>, commit `40f4dc415f381a614c83eb449cb1334d5de2df87`. It has two commits more:

* Pieces whose hash is wrong aren't taken for good at a restart. Upstream only minds those that can't be read, so after a
  power failure a broken file could count as complete.
* `SessionOptions::web_seed_concurrency`: upstream fetches one piece at a time from a web seed, this 8. For another number
  set the option in `crates/torrent/src/lib.rs`, next to `web_seed_filter`.

One web seed on loopback, 64 MiB in pieces of 1 MiB, each answer delayed (MiB/s):

| Delay | upstream | 1 | 4 | 8 | 32 |
|---|---|---|---|---|---|
| 0 ms | 318.7 | 328.3 | 755.0 | 910.5 | 837.8 |
| 20 ms | 43.4 | 43.4 | 145.2 | 219.8 | 315.5 |
| 50 ms | 18.8 | 18.9 | 65.0 | 105.1 | 156.9 |
| 100 ms | 9.7 | 9.7 | 33.8 | 54.6 | 84.1 |

Measured again with `cargo test -p librqbit --lib -- --ignored --nocapture web_seed_speed` in the fork.

## Updating

Copy the two `src` folders, their `Cargo.toml` without `[dev-dependencies]`, and the versions upstream's root manifest
gives the dependencies. Then rebase the fork's two commits onto the librqbit commit of upstream's `[patch.crates-io]`, and
set the commits in the root `Cargo.toml` to the result.
