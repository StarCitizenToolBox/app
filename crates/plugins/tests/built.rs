//! The plugins of the plugins repository on the real modules, without a
//! window. They need its builds:
//! `PLUGINS=<plugins>/dist cargo test -p sctoolbox-plugins --test built -- --ignored`.

#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::testing::{FakeApp, FakeWeb, Page};
use sctoolbox_plugins::{Plugins, manifest::EventName, signing::Keys, store::Config};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LOG: &str = include_str!("fixtures/game-log.txt");

fn built(id: &str) -> PathBuf {
    PathBuf::from(std::env::var("PLUGINS").expect("PLUGINS is the folder with the builds")).join(id)
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(Result::unwrap) {
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

fn open(id: &str, app: &Arc<FakeApp>, data: &Path) -> Page {
    Page::open(&built(id), app.clone(), data, |modules| modules).unwrap()
}

#[test]
#[ignore = "needs the plugins repository"]
fn the_log_analyzer_reads_and_follows_the_log() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("LIVE");
    write(&game.join("Game.log"), LOG);
    let crash =
        "<2027-01-01T12:05:00.000Z> Cloud Imperium Games public crash handler taking over\nDXGI_ERROR_DEVICE_REMOVED\n";
    write(&game.join("logbackups/Game Build(1) 01 Jan 27.log"), &format!("{LOG}{crash}"));
    let app = Arc::new(FakeApp { game: Some(game.clone()), ..FakeApp::default() });
    let page = open("log-analyzer", &app, &root.path().join("data"));

    for text in [
        "Player Test_Pilot logged in...",
        "Mode: pu   Time taken: 42.25 seconds",
        "Player ID: Test_Pilot   Location: Stanton2_Orison",
        "Collision vehicle: ANVL_Hornet_F7A_Mk2_100   Collision distance: 12.50",
        "Damage level: 2 (Disintegration)   Responsible party: Test_Pilot",
        "Victim ID: Test_Pilot",
        "2 hours 3 minutes 4 seconds",
    ] {
        page.wait_text(text).unwrap();
    }

    page.change("filter", json!("player_login")).unwrap();
    page.wait(|page| !page.outline().contains("Collision vehicle")).unwrap();
    page.change("filter", json!("all")).unwrap();
    page.change("search", json!("ORISON")).unwrap();
    page.wait(|page| page.outline().contains("Stanton2_Orison") && !page.outline().contains("42.25")).unwrap();
    page.change("search", json!("")).unwrap();

    // An earlier log, with its crash.
    page.change("file", json!("logbackups/Game Build(1) 01 Jan 27.log")).unwrap();
    page.wait_text("Your GPU has crashed!").unwrap();
    page.press("Troubleshooting guide").unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !app.asked().iter().any(|asked| asked.starts_with("open https://www.bilibili.com/")) {
        assert!(Instant::now() < end, "{:?}", app.asked());
    }
}

#[test]
#[ignore = "needs the plugins repository"]
fn the_log_analyzer_collects_earlier_sessions_in_the_background() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("LIVE");
    write(&game.join("Game.log"), LOG);
    write(&game.join("logbackups/first.log"), LOG);
    write(&game.join("logbackups/second.log"), LOG);
    let app = Arc::new(FakeApp { game: Some(game.clone()), ..FakeApp::default() });
    let plugins = Plugins::open(Config {
        folder: root.path().join("plugins"),
        bundled: None,
        app,
        http: Arc::new(FakeWeb::default()),
        elevate: Arc::new(sctoolbox_plugins::places::NoElevation),
        keys: Keys::from_json(r#"{"stable":{},"beta":{}}"#).unwrap(),
        base: "https://plugins.invalid".into(),
        only: None,
        extend: Box::new(|modules| modules),
        changed: Arc::new(|| {}),
    });
    copy(&built("log-analyzer"), &plugins.dev_folder().join("log-analyzer"));
    plugins.set_developer(true).unwrap();
    plugins.consent("log-analyzer").unwrap();
    let session = plugins.page("log-analyzer", Arc::new(|| {})).unwrap();
    let sees = |text: &str| {
        let end = Instant::now() + Duration::from_secs(30);
        while !session.page().is_some_and(|page| page.outline().contains(text)) {
            let log = [session.log(), plugins.worker_log("log-analyzer", "collect")].concat();
            let page = session.page().map(|page| page.outline()).unwrap_or_default();
            assert!(Instant::now() < end, "no {text:?}: {:?}\n{log:?}\n{page}", session.state());
            plugins.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    sees("Test_Pilot");
    let tabs = session.page().unwrap();
    let change = tabs.find(&|node| node.kind == "tabs").unwrap().handler("onChange").unwrap();
    session.press(change, vec![json!("sessions")], true);
    // Twice two hours, three minutes and four seconds.
    sees("4 hours 6 minutes 8 seconds");

    // The game goes on writing.
    session.press(change, vec![json!("log")], true);
    let more = "<2027-01-01T13:00:00.000Z> [Notice] <X> [CIG] CCIGBroker::FastShutdown\n";
    write(&game.join("Game.log"), &format!("{LOG}{more}"));
    plugins.event(EventName::GameLogChanged);
    sees("Game Close");
}

#[test]
#[ignore = "needs the plugins repository"]
fn the_shader_cache_is_cleared_as_v3_does() {
    let root = tempfile::tempdir().unwrap();
    let shaders = root.path().join("Star Citizen");
    let all = ["starcitizen_sc-alpha-4.10_0", "starcitizen_sc-alpha-4.11_0", "starcitizen_old", "odd", "Crashes"];
    let fill = || {
        for name in all {
            write(&shaders.join(name).join("cache/a.bin"), "0123456789");
            write(&shaders.join(name).join("GraphicsSettings/GraphicsSettings.json"), "{}");
        }
        write(&shaders.join("loose.txt"), "stays");
    };
    let has = |name: &str, file: &str| shaders.join(name).join(file).exists();
    fill();
    let app = Arc::new(FakeApp { shaders: Some(shaders.clone()), ..FakeApp::default() });
    let page = open("game-repair", &app, &root.path().join("data"));
    let clean = |mode: &str, toasts: usize| {
        page.wait(|page| page.find(&|node| node.text("label") == "Clear" && !node.flag("disabled")).is_some()).unwrap();
        page.press("Clear").unwrap();
        page.wait(|page| page.find(&|node| node.kind == "dialog").is_some()).unwrap();
        page.press(mode).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while app.asked().iter().filter(|asked| asked.starts_with("toast good")).count() < toasts {
            assert!(Instant::now() < end, "{:?} {:?}", app.asked(), page.session.log());
        }
    };
    // By name, as v3 sorts them.
    clean("Keep the latest", 1);
    let newest = "starcitizen_sc-alpha-4.11_0";
    assert!(has(newest, "cache/a.bin") && !has("starcitizen_sc-alpha-4.10_0", "cache"));
    assert!(has("starcitizen_old", "GraphicsSettings/GraphicsSettings.json"));
    assert!(!shaders.join("odd").exists() && has("Crashes", "cache/a.bin") && shaders.join("loose.txt").exists());

    clean("Clear all", 2);
    assert!(!has(newest, "cache") && has(newest, "GraphicsSettings/GraphicsSettings.json"));
    assert!(has("Crashes", "cache/a.bin"));
}
