//! A plugin's overlay: turning it on, what it and the page tell each other,
//! its sounds and hotkeys.

#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::store::{Config, Game, Problem, Screen};
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, PLAIN, TestKey, test_keys};
use sctoolbox_plugins::{Plugins, Session, State};
use serde_json::{Value as Json, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PAGE: &str = "var __plugin = (() => { const got = []; let state = {}; let error = '';
    const button = (label, work) => ({ t: 'button', p: { label, onPress: () => work().catch((e) => { error = e.kind }) }, c: [] });
    return { default: plain({
        start: () => { sct.listen('overlay', (batch) => { state = batch.at(-1) }) },
        onMessage: (message, from) => { got.push(from + ':' + message) },
        view: () => ({ t: 'view', p: {}, c: [
            { t: 'text', p: { value: [state.on, state.preview, state.game, state.width, state.shown, state.problem].join(' ') + ' | ' + got.join(' ') + ' | ' + error }, c: [] },
            button('start', () => sct.call('overlay.start', { recordable: true })),
            button('stop', () => sct.call('overlay.stop')),
            button('preview', () => sct.call('overlay.preview', { on: !state.preview })),
            button('post', async () => { got.push('sent:' + await sct.call('plugin.post', { to: 'overlay', message: 'hello' })) }),
            button('play', () => sct.call('sound.play', { asset: 'a.wav', volume: 0.5 })),
            button('gone', () => sct.call('sound.play', { asset: 'b.wav' })),
        ] }) }) } })();";

const OVERLAY: &str = "var __plugin = (() => { const got = []; return { default: plain({
        start: () => { sct.listen('hotkey', () => { got.push('key') }, { key: 'Ctrl+Alt+F8' }) },
        onMessage: async (message, from) => { got.push(from + ':' + message); await sct.call('plugin.post', { to: 'page', message: 'yes' }) },
        view: () => ({ t: 'text', p: { value: sct.info.view + ' ' + sct.info.size[0] + ' | ' + got.join(' ') }, c: [] }) }) } })();";

struct Bench {
    folder: tempfile::TempDir,
    app: Arc<FakeApp>,
}

fn bench(manifest: &dyn Fn(&mut Json)) -> Bench {
    let bench = Bench { folder: tempfile::tempdir().unwrap(), app: Arc::default() };
    let mut json = json!({
        "id": "test", "name": { "en": "Test" }, "description": { "en": "Test" }, "version": "1.0.0", "api": "1.0",
        "icon": "puzzle", "author": "test", "main": "main.js", "overlay": { "main": "over.js" },
        "capabilities": [{ "name": "overlay.show" }, { "name": "sound.play" }, { "name": "hotkey.listen", "keys": ["Ctrl+Alt+F8"] }],
    });
    manifest(&mut json);
    let folder = bench.folder.path().join("plugins/dev/test");
    std::fs::create_dir_all(folder.join("assets")).unwrap();
    let write = |name: &str, data: &[u8]| std::fs::write(folder.join(name), data).unwrap();
    write("manifest.json", json.to_string().as_bytes());
    write("main.js", format!("{PLAIN}{PAGE}").as_bytes());
    write("over.js", format!("{PLAIN}{OVERLAY}").as_bytes());
    write("assets/a.wav", b"RIFF....WAVE");
    bench
}

fn open(folder: &Path, app: &Arc<FakeApp>) -> Plugins {
    Plugins::open(Config {
        folder: folder.join("plugins"),
        bundled: None,
        app: app.clone(),
        http: Arc::new(FakeWeb::default()),
        elevate: Arc::new(NoElevation),
        keys: test_keys(&TestKey::new(1), &TestKey::new(2)),
        base: "https://plugins.example.org".into(),
        only: None,
        extend: Box::new(|modules| modules),
        changed: Arc::new(|| {}),
    })
}

impl Bench {
    fn open(&self) -> Plugins {
        open(self.folder.path(), &self.app)
    }

    fn installed(&self) -> Plugins {
        let plugins = self.open();
        plugins.set_developer(true).unwrap();
        plugins.consent("test").unwrap();
        plugins
    }
}

fn wait(session: &Session, text: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    while !session.page().is_some_and(|page| page.outline().contains(text)) {
        assert!(
            Instant::now() < end,
            "no {text:?}: {:?} {:?}",
            session.page().map(|page| page.outline()),
            session.log()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn press(session: &Session, label: &str, pressed: bool) {
    let page = session.page().unwrap();
    let handler = page.find(&|node| node.text("label") == label).unwrap().handler("onPress").unwrap();
    session.press(handler, Vec::new(), pressed);
}

fn page(plugins: &Plugins) -> Arc<Session> {
    plugins.page("test", Arc::new(|| {})).unwrap()
}

#[test]
fn an_overlay_is_on_until_it_is_stopped() {
    let bench = bench(&|_| {});
    let plugins = bench.installed();
    let of_page = page(&plugins);
    wait(&of_page, "false false none 0 false");
    assert!(plugins.overlays().is_empty() && !plugins.list()[0].overlay.as_ref().unwrap().on);

    // Never on its own.
    press(&of_page, "start", false);
    wait(&of_page, "| denied");
    press(&of_page, "start", true);
    wait(&of_page, "true false none");
    let wanted = plugins.overlays();
    assert!(wanted.len() == 1 && wanted[0].recordable && !wanted[0].preview);

    plugins.set_screen(Screen { game: Game::Front, size: (2560.0, 1440.0), shown: true, problem: None });
    wait(&of_page, "true false front 2560 true");
    let overlay = plugins.overlay("test", Arc::new(|| {})).unwrap();
    wait(&overlay, "overlay 2560 |");
    press(&of_page, "post", true);
    wait(&of_page, "overlay:yes");
    wait(&of_page, "sent:true");
    wait(&overlay, "page:hello");

    // It doesn't need the page, and is on again with the next start.
    drop(of_page);
    assert_eq!(overlay.state(), State::Running);
    drop(plugins);
    let plugins = bench.open();
    assert_eq!(plugins.overlays().len(), 1);
    let overlay = plugins.overlay("test", Arc::new(|| {})).unwrap();
    plugins.stop_overlay("test").unwrap();
    assert!(matches!(overlay.state(), State::Stopped(_)) && plugins.overlays().is_empty());
}

#[test]
fn turning_the_plugin_off_ends_its_overlay() {
    let bench = bench(&|_| {});
    let plugins = bench.installed();
    let of_page = page(&plugins);
    wait(&of_page, "false false");
    press(&of_page, "start", true);
    wait(&of_page, "true false");
    let overlay = plugins.overlay("test", Arc::new(|| {})).unwrap();
    plugins.set_enabled("test", false).unwrap();
    assert!(matches!(overlay.state(), State::Stopped(_)) && plugins.overlays().is_empty());
    plugins.set_enabled("test", true).unwrap();
    assert_eq!(plugins.overlays().len(), 1);
}

#[test]
fn a_preview_lasts_as_long_as_the_page() {
    let bench = bench(&|_| {});
    let plugins = bench.installed();
    let of_page = page(&plugins);
    wait(&of_page, "false false");
    press(&of_page, "preview", true);
    wait(&of_page, "false true");
    assert!(plugins.overlays()[0].preview);
    press(&of_page, "preview", true);
    wait(&of_page, "false false");
    assert!(plugins.overlays().is_empty());
    press(&of_page, "preview", true);
    wait(&of_page, "false true");
    drop(of_page);
    assert!(plugins.overlays().is_empty());
}

#[test]
fn one_that_failed_waits_for_the_user() {
    let bench = bench(&|_| {});
    let plugins = bench.installed();
    let of_page = page(&plugins);
    wait(&of_page, "false false");
    press(&of_page, "start", true);
    wait(&of_page, "true false");
    plugins.overlay_failed("test", "broke".into());
    wait(&of_page, "true false none 0 false broke");
    assert!(plugins.overlays().is_empty());
    assert_eq!(plugins.list()[0].overlay.as_ref().unwrap().failed.as_deref(), Some("broke"));
    press(&of_page, "start", true);
    wait(&of_page, "true false none 0 false  |");
    assert_eq!(plugins.overlays().len(), 1);
}

#[test]
fn sounds_come_from_the_package_and_hotkeys_from_the_manifest() {
    let bench = bench(&|_| {});
    let plugins = bench.installed();
    let of_page = page(&plugins);
    wait(&of_page, "false false");
    press(&of_page, "gone", true);
    wait(&of_page, "| missing");
    press(&of_page, "play", true);
    let end = Instant::now() + Duration::from_secs(20);
    while bench.app.asked().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(bench.app.asked(), ["sound of 12 bytes at 0.5"]);

    let overlay = plugins.overlay("test", Arc::new(|| {})).unwrap();
    while bench.app.hotkeys.lock().unwrap().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    let (keys, pressed) = bench.app.hotkeys.lock().unwrap().pop().unwrap();
    assert_eq!(keys, "Ctrl+Alt+F8");
    pressed();
    wait(&overlay, "| key");
}

#[test]
fn the_manifest_says_both_or_neither() {
    for without in ["overlay", "capabilities"] {
        let bench = bench(&|manifest| drop(manifest.as_object_mut().unwrap().remove(without)));
        let plugins = bench.open();
        plugins.set_developer(true).unwrap();
        let problem = plugins.list().remove(0).problem;
        assert!(matches!(problem, Some(Problem::Broken(_))), "{without}: {problem:?}");
    }
}
