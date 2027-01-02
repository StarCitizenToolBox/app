//! Against the SDK's own stand-in for the game.

#![allow(clippy::unwrap_used)]

use sc_telemetry_mock::MockServer;
use sc_telemetry_proto::v1::{self as sc, TelemetryStreamResponse};
use sctoolbox_plugins::native::{AppEvents, modules};
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, PLAIN, Page};
use sctoolbox_telemetry::{Connection, Desk, Service, Telemetry};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SECRET: &str = "pilot-vanguard-missile";

/// The user: allows it, with this passphrase, or not.
struct User {
    service: Service,
    allows: bool,
    asked: Mutex<u32>,
}

impl Desk for User {
    fn ask(&self, _: &str, actions: bool) -> bool {
        *self.asked.lock().unwrap() += 1;
        if self.allows {
            // As the app's dialog: turned on once more, it would connect anew.
            if !self.service.status().enabled {
                self.service.turn_on(SECRET).unwrap();
            }
            self.service.allow_actions(actions).unwrap();
        }
        self.allows
    }
}

struct Bench {
    page: Page,
    service: Service,
    user: Arc<User>,
    folder: tempfile::TempDir,
}

/// A page that listens, asks and triggers, before a game at `port`.
fn bench(port: u16, allows: bool, script: &str) -> Bench {
    bench_again(port, allows, script, Duration::from_secs(20))
}

/// `again`: after how long a refused passphrase is tried again.
fn bench_again(port: u16, allows: bool, script: &str, again: Duration) -> Bench {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("telemetry.json");
    std::fs::write(&file, json!({ "port": port }).to_string()).unwrap();
    let service = Service::open_with(file, again);
    let user = Arc::new(User { service: service.clone(), allows, asked: Mutex::default() });
    let app = Arc::new(FakeApp::default());
    let (web, rights) = (Arc::new(FakeWeb::default()), Arc::new(NoElevation));
    let modules = modules(&(app as _), &folder.path().join("data"), web, rights, &AppEvents::default());
    let modules = modules.with(Telemetry::new(service.clone(), user.clone()));
    let manifest = json!({
        "id": "test", "name": { "en": "Test" }, "description": { "en": "Test" }, "version": "1.0.0", "api": "1.0",
        "author": "Test", "icon": "puzzle", "main": "main.js",
        "capabilities": [{ "name": "telemetry.read" }, { "name": "telemetry.act", "actions": ["v_toggle_landing_system", "v_lights"] }],
    });
    let script = format!("(() => {{ {PLAIN} {script} }})()");
    Bench { page: Page::script(&script, manifest, &modules).unwrap(), service, user, folder }
}

const SCRIPT: &str = r"
    const h = (t, p, ...c) => ({ t, p, c: c.map((part) => typeof part === 'string' ? { t: 'text', p: { value: part }, c: [] } : part), k: p.key })
    const shown = { status: '', frame: '', events: 0, answer: '' }
    const say = (work) => async () => {
        try { shown.answer = JSON.stringify(await work()) } catch (error) { shown.answer = error.kind }
    }
    return plain({
        start() {
            sct.listen('telemetry-status', (batch) => { shown.status = batch.at(-1).connection })
            sct.listen('telemetry', (batch) => {
                for (const frame of batch) {
                    if (frame.events) shown.events += frame.events.events.length
                    else shown.frame = JSON.stringify(frame)
                }
            }, { parts: ['game', 'actor', 'events'] })
        },
        view: () => h('view', {}, `status ${shown.status}`, `frame ${shown.frame}`, `events ${shown.events}.`, `answer ${shown.answer}.`,
            h('button', { label: 'ask', onPress: say(() => sct.call('telemetry.askToEnable')) }),
            h('button', { label: 'act', onPress: say(() => sct.call('telemetry.askToAct')) }),
            h('button', { label: 'eject', onPress: say(() => sct.call('telemetry.trigger', { action: 'v_eject' })) }),
            h('button', { label: 'list', onPress: say(() => sct.call('telemetry.actions')) }),
            h('button', { label: 'twice', onPress: say(async () => {
                const first = await sct.call('telemetry.trigger', { action: 'v_toggle_landing_system' })
                const second = await sct.call('telemetry.trigger', { action: 'v_toggle_landing_system' }).catch((error) => error.kind)
                return [first, second]
            }) })),
    })";

/// A death in the first frame; the details of the contract come only there.
fn frames() -> Vec<TelemetryStreamResponse> {
    let details = sc::ContractDetails { title: "Deliver".into(), ..Default::default() };
    let frame = |i: u32| {
        let contract = sc::ActorContract { revision: 4, details: (i == 0).then(|| details.clone()) };
        let event = sc::GameEvent { r#type: sc::game_event::GameEventType::ActorDead.into() };
        TelemetryStreamResponse {
            header: Some(sc::FrameHeader { sequence: i.into(), ..Default::default() }),
            game: Some(sc::GameFrame::default()),
            vehicle: Some(sc::VehicleFrame::default()),
            actor: Some(sc::ActorFrame {
                state: Some(sc::ActorState { tracked_contract: Some(contract), ..Default::default() }),
                vitals: Some(sc::ActorVitals { heart_rate: 71.3, ..Default::default() }),
                ..Default::default()
            }),
            events: (i == 0).then(|| sc::EventsFrame { events: vec![event] }),
            ..Default::default()
        }
    };
    (0..4000).map(frame).collect()
}

async fn game(passphrase: &str) -> MockServer {
    let game = MockServer::builder().frames(frames()).interval(Duration::from_millis(20)).passphrase(passphrase);
    game.actions([("v_toggle_landing_system", "spaceship_general")]).start().await
}

#[tokio::test(flavor = "multi_thread")]
async fn from_the_question_to_the_frames_and_back() {
    let game = game(SECRET).await;
    let bench = bench(game.addr().port(), true, SCRIPT);
    let page = &bench.page;
    page.wait_text("status off").unwrap();
    assert_eq!(game.counters().stream_opens, 0);

    page.press("ask").unwrap();
    page.wait_text("status connected").unwrap();
    page.wait_text("events 1.").unwrap();
    let words = page.wait_text("Deliver").unwrap().outline();
    // What was asked for and the header, nothing else; numbers as they are.
    assert!(words.contains("71.3") && words.contains("sequence") && !words.contains("vehicle"), "{words}");

    // Reading is one yes, acting another.
    page.press("twice").unwrap();
    page.wait_text("answer unavailable.").unwrap();
    page.press("act").unwrap();
    page.wait_text("answer true.").unwrap();
    page.press("list").unwrap();
    // What the manifest declares, also if the game doesn't list it.
    let words = page.wait_text("holdable").unwrap().outline();
    let lists =
        |name: &str, there: bool| words.contains(&format!(r#"\"available\":{there},\"#)) && words.contains(name);
    assert!(lists("v_toggle_landing_system", true) && lists("v_lights", false), "{words}");
    page.press("eject").unwrap();
    page.wait_text("answer denied.").unwrap();
    assert!(game.counters().trigger_calls.is_empty());
    page.press("twice").unwrap();
    page.wait_text(r#"answer [\"OK\",\"denied\"]."#).unwrap();
    assert_eq!(game.counters().trigger_calls.len(), 1);

    bench.service.turn_off().unwrap();
    page.wait_text("status off").unwrap();
    let kept = std::fs::read_to_string(bench.folder.path().join("telemetry.json")).unwrap();
    assert!(kept.contains(r#""actions": false"#));
    assert!(!kept.contains("passphrase") && kept.contains("port"), "{kept}");
}

#[test]
fn what_is_told_last_is_what_is() {
    let folder = tempfile::tempdir().unwrap();
    let service = Service::open(folder.path().join("telemetry.json"));
    let heard = Arc::new(Mutex::new(Vec::new()));
    let (changes, hears) = (service.clone(), heard.clone());
    let _guard = service.watch(move |status| {
        // As if another thread changed and told it just before this one is heard.
        if status.enabled && !status.actions {
            changes.allow_actions(true).unwrap();
        }
        hears.lock().unwrap().push(status.actions);
    });
    service.turn_on(SECRET).unwrap();
    assert!(service.status().actions);
    assert_eq!(heard.lock().unwrap().last(), Some(&true), "{heard:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_listens_nobody_connects() {
    let game = game(SECRET).await;
    let bench = bench(game.addr().port(), true, SCRIPT);
    bench.page.wait_text("status off").unwrap();
    bench.page.press("ask").unwrap();
    bench.page.wait_text("status connected").unwrap();
    bench.page.session.close();
    for _ in 0..200 {
        if bench.service.status().connection == Connection::Off {
            return assert!(bench.service.status().enabled);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("still {:?}", bench.service.status());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_no_is_a_no() {
    let bench = bench(1, false, SCRIPT);
    bench.page.wait_text("status off").unwrap();
    for _ in 0..2 {
        bench.page.press("ask").unwrap();
        bench.page.wait_text("answer false.").unwrap();
    }
    assert_eq!(*bench.user.asked.lock().unwrap(), 1);
    assert!(!bench.service.status().enabled);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_passphrase_is_told_and_can_be_changed() {
    let game = game("other").await;
    let bench = bench(game.addr().port(), true, SCRIPT);
    bench.page.wait_text("status off").unwrap();
    bench.page.press("ask").unwrap();
    bench.page.wait_text("status unauthorized").unwrap();
    bench.service.turn_on("other").unwrap();
    bench.page.wait_text("status connected").unwrap();
}

/// As one that was started before its `user.cfg` was changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_game_started_anew_is_heard() {
    let game = game("another").await;
    let bench = bench_again(game.addr().port(), true, SCRIPT, Duration::from_millis(100));
    bench.page.wait_text("status off").unwrap();
    bench.page.press("ask").unwrap();
    bench.page.wait_text("status unauthorized").unwrap();
    game.reconfigure(|now| now.passphrase = Some(SECRET.into()));
    bench.page.wait_text("status connected").unwrap();
}
