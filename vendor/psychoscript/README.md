# PsychoScript, changed

`rust/crates/psychoscript` from <https://github.com/anomalyco/psychoscript>, commit
`8e22e3f360341c831c7483b6fa3589da310fd180`, the one rune is built with. MIT: see `LICENSE`.

Upstream can only end a run after a time set before it began. Plugins may compute for as long as they are needed, so
the app has to be able to end them at any moment:

* `src/diagnostic.rs`: `Limits::stop`, a flag another thread sets.
* `src/vm.rs`: `check_time` looks at it.
* `src/snapshot.rs`: a restored run has none.

Left out: `tests`, `examples` and the `[dev-dependencies]`. `Cargo.toml` has what it inherits from upstream's workspace.
To take a newer commit, copy its `src` and make these changes again. To be offered upstream.
