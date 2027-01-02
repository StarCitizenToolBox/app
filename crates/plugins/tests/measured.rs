//! What a call, an event and a change of the page cost, in TypeScript and in
//! Rust. Needs the plugins repo beside, with `node scripts/build.mjs bench/bench-ts
//! bench/bench-rust`:
//!
//! `cargo test --release -p sctoolbox-plugins --features testing --test measured -- --ignored --nocapture`

#![allow(clippy::unwrap_used)]

#[path = "phone/mod.rs"]
mod phone;

use phone::{Tls, secure};
use sctoolbox_plugins::Plugins;
use sctoolbox_plugins::module::{Caller, Capability, EventSource, HostError, Module, Op, Sink};
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::server::Times;
use sctoolbox_plugins::store::{Choice, Config};
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, Page, TestKey, test_keys};
use sctoolbox_plugins::tree::Node;
use serde_json::{Value as Json, json};
use std::any::Any;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

#[derive(Clone, Default)]
struct Bench(Arc<Mutex<Option<Sink>>>);

impl Module for Bench {
    fn name(&self) -> &'static str {
        "bench"
    }
    fn capabilities(&self) -> Vec<Capability> {
        Vec::new()
    }
    fn ops(&self) -> &'static [Op] {
        &[Op { name: "echo", needs: None }, Op { name: "rows", needs: None }]
    }
    fn events(&self) -> &'static [EventSource] {
        &[EventSource { name: "bench", needs: None, live: false }]
    }
    fn subscribe(&self, _: &str, _: &Json, _: &Caller, sink: Sink) -> Result<Box<dyn Any + Send>, HostError> {
        *self.0.lock().unwrap() = Some(sink);
        Ok(Box::new(()))
    }
    fn call(&self, op: &str, args: &Json, _: &Caller) -> Result<Json, HostError> {
        if op == "rows" {
            let row = |i| json!({ "name": format!("file {i}."), "size": i * 1013, "modified": "2026-12-30" });
            return Ok((args["from"].as_u64().unwrap()..args["to"].as_u64().unwrap()).map(row).collect());
        }
        Ok(args.clone())
    }
}

/// About as large as a frame of the game's telemetry, and with 200 numbers that
/// are another each time.
fn frame(number: u32) -> Json {
    let values: Vec<f64> = (0..200).map(|i| f64::from(number) * 1.37 + f64::from(i) * 0.11).collect();
    let parts: Vec<_> = (0..40)
        .map(|i| json!({ "name": format!("component {i}"), "state": "ONLINE", "power": 0.5, "on": true }))
        .collect();
    json!({ "header": { "sequence": number, "time": 12.5 }, "values": values, "vehicle": { "components": parts } })
}

/// What the script's own thread computed so far.
fn computed(name: &str) -> Duration {
    let tasks = std::fs::read_dir("/proc/self/task").unwrap().flatten().map(|task| task.path());
    let read = |path: &Path, file: &str| std::fs::read_to_string(path.join(file)).unwrap_or_default();
    let ours = tasks.filter(|task| read(task, "comm").trim() == &name[..name.len().min(15)]);
    let spent = ours.map(|task| read(&task, "schedstat").split(' ').next().unwrap().parse::<u64>().unwrap_or(0));
    Duration::from_nanos(spent.sum())
}

fn says(page: &Page, text: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    let has = |node: &Node| node.text("value").contains(text);
    let said = |page: Arc<Node>| {
        page.children.first().is_some_and(|line| has(line) || line.children.iter().any(|inner| has(inner)))
    };
    while !page.session.page().is_some_and(said) {
        assert!(Instant::now() < end, "{text}: {:?} {:?}", page.session.state(), page.session.log());
        std::thread::sleep(Duration::from_micros(200));
    }
}

#[test]
#[ignore = "a measurement, for a release build"]
fn both_languages() {
    let root = std::env::var_os("SCTOOLBOX_PLUGINS")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../plugins"), PathBuf::from);
    println!(
        "{:>6} {:>12} {:>12} {:>12} {:>12} {:>12} {:>12}   µs of computing",
        "", "call", "event", "200 texts", "1000 parts", "one of 1000", "10000 shapes"
    );
    for kind in ["ts", "rust"] {
        let bench = Bench::default();
        let data = tempfile::tempdir().unwrap();
        let name = format!("plugin-bench-{kind}");
        let page =
            Page::open(&only_page(&root, kind, data.path()), Arc::new(FakeApp::default()), data.path(), |modules| {
                modules.with(bench.clone())
            })
            .unwrap();
        says(&page, "frame 0");
        let mut number = 0;
        let mut measure = |rounds: u32, f: &mut dyn FnMut(u32)| {
            let before = computed(&name);
            for _ in 0..rounds {
                number += 1;
                f(number);
            }
            (computed(&name) - before).as_secs_f64() * 1e6 / f64::from(rounds)
        };
        let mut done = 0;
        let mut calls = |_: u32| {
            done += 1;
            page.press("calls").unwrap();
            says(&page, &format!("done {done}"));
            // The pool of a page's computing time fills again.
            std::thread::sleep(Duration::from_millis(300));
        };
        measure(1, &mut calls);
        let call = measure(5, &mut calls) / 1000.0;
        let sink = bench.0.lock().unwrap().clone().unwrap();
        let mut frames = |number: u32| {
            sink.send(frame(number));
            says(&page, &format!("frame {number},"));
            std::thread::sleep(Duration::from_millis(5));
        };
        measure(50, &mut frames);
        let event = measure(300, &mut frames);
        page.press("values").unwrap();
        measure(50, &mut frames);
        let texts = measure(300, &mut frames);
        page.press("parts").unwrap();
        page.wait_text("part 499").unwrap();
        let mut n = 0;
        let mut one = |_: u32| {
            n += 1;
            page.press("one").unwrap();
            says(&page, &format!("n {n},"));
            std::thread::sleep(Duration::from_millis(5));
        };
        measure(20, &mut one);
        let change = measure(200, &mut one);
        page.press("shapes").unwrap();
        let canvas = |node: &Node| node.find(&|node| node.kind == "canvas").map(|node| node.text("canvas").to_string());
        page.wait(|node| canvas(node).is_some()).unwrap();
        measure(20, &mut one);
        let shapes = measure(100, &mut one);
        let drawn = page.session.picture(&canvas(&page.session.page().unwrap()).unwrap()).unwrap();
        assert_eq!(drawn.items.len(), 10_000);
        let mut parts = |_: u32| {
            page.press("values").unwrap();
            page.wait(|node| node.find(&|node| node.text("value") == "part 499: 0").is_none()).unwrap();
            page.press("parts").unwrap();
            page.wait_text("part 499").unwrap();
        };
        page.press("parts").unwrap();
        let parts = measure(20, &mut parts);
        println!("{kind:>6} {call:>12.1} {event:>12.0} {texts:>12.0} {parts:>12.0} {change:>12.0} {shapes:>12.0}");
    }
}

/// What the process holds, in MB.
fn held() -> f64 {
    let pages = std::fs::read_to_string("/proc/self/statm").unwrap();
    pages.split(' ').nth(1).unwrap().parse::<f64>().unwrap() * 4096.0 / 1e6
}

/// The viewer's listing: 1.43 million rows that stay native, 15 in sight.
/// One language in a process (`KIND=rust`), or the memory of the first counts for both.
#[test]
#[ignore = "a measurement, for a release build"]
fn a_long_listing() {
    let kind = std::env::var("KIND").unwrap_or_else(|_| "ts".into());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../plugins");
    let (data, bench, before) = (tempfile::tempdir().unwrap(), Bench::default(), held());
    let folder = only_page(&root, &kind, data.path());
    let page = Page::open(&folder, Arc::new(FakeApp::default()), data.path(), |modules| modules.with(bench)).unwrap();
    says(&page, "frame 0");
    let open = held() - before;
    page.press("listing").unwrap();
    let name = format!("plugin-bench-{kind}");
    let scroll = |from: usize, step: usize, rounds: usize| {
        let (spent, began) = (computed(&name), Instant::now());
        for i in 0..rounds {
            let first = from + i * step;
            page.session.rows("files", first, first + 15);
            page.wait(|node| node.find(&|node| node.text("value") == format!("file {}.", first + 14)).is_some())
                .unwrap();
        }
        let each = |time: Duration| time.as_secs_f64() * 1e6 / rounds as f64;
        // Between steps a page's computing time fills again.
        std::thread::sleep(Duration::from_millis(500));
        (each(computed(&name) - spent), each(began.elapsed() - Duration::from_millis(500)))
    };
    scroll(0, 3, 50);
    let (near, near_wall) = scroll(200, 3, 200);
    let (far, far_wall) = scroll(100_000, 5000, 100);
    let size = std::fs::metadata(folder.join(if kind == "ts" { "main.js" } else { "main.wasm" }));
    println!(
        "{kind:>5}: 3 rows further {near:.0} µs ({near_wall:.0} until drawn), elsewhere {far:.0} µs ({far_wall:.0}), \
         memory {open:.1} MB when open, {:.1} after scrolling, script {} KB",
        held() - before,
        size.unwrap().len() / 1000
    );
}

type Phone = WebSocket<Tls>;

/// One that was let in, on a connection of its own.
fn phone(plugins: &Plugins, id: &str, host: &str) -> Phone {
    let pairing = plugins.pair(id).unwrap();
    let body = json!({ "code": pairing.digits }).to_string();
    let head = format!("host: {host}\r\norigin: https://{host}\r\ncontent-type: application/json");
    let mut stream = secure(TcpStream::connect(host).unwrap());
    write!(stream, "POST /~/pair HTTP/1.1\r\n{head}\r\ncontent-length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let cookie = answer.lines().find_map(|line| line.strip_prefix("set-cookie: ")?.split(';').next()).expect(&answer);
    let mut request = format!("wss://{host}/~/socket").into_client_request().unwrap();
    request.headers_mut().insert("cookie", cookie.parse().unwrap());
    request.headers_mut().insert("origin", format!("https://{host}").parse().unwrap());
    tungstenite::client(request, secure(TcpStream::connect(host).unwrap())).unwrap().0
}

fn read(phone: &mut Phone) -> Json {
    loop {
        if let Message::Text(text) = phone.read().unwrap() {
            return serde_json::from_str(&text).unwrap_or_default();
        }
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to)
        } else {
            let _ = std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// The plugin without its server, which a page alone doesn't have.
fn only_page(root: &Path, kind: &str, into: &Path) -> PathBuf {
    let folder = into.join(format!("bench-{kind}"));
    copy(&root.join("dist").join(format!("bench-{kind}")), &folder);
    let file = folder.join("manifest.json");
    let mut manifest: Json = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    manifest.as_object_mut().unwrap().remove("server");
    manifest["capabilities"] = json!([]);
    std::fs::write(file, manifest.to_string()).unwrap();
    folder
}

/// What it costs the server's script to send, and how long until the last of
/// it is there.
#[test]
#[ignore = "a measurement, for a release build"]
fn servers_of_both_languages() {
    let root = std::env::var_os("SCTOOLBOX_PLUGINS")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../plugins"), PathBuf::from);
    println!(
        "{:>6} {:>8} {:>18} {:>18}   µs for one message of 1.5 KB",
        "", "phones", "each in order", "only the newest"
    );
    for kind in ["ts", "rust"] {
        let data = tempfile::tempdir().unwrap();
        let id = format!("bench-{kind}");
        let plugins = Plugins::open(Config {
            folder: data.path().join("plugins"),
            bundled: None,
            app: Arc::new(FakeApp::default()),
            http: Arc::new(FakeWeb::default()),
            elevate: Arc::new(NoElevation),
            keys: test_keys(&TestKey::new(1), &TestKey::new(2)),
            base: "https://plugins.example.org".into(),
            only: None,
            extend: Box::new(|modules| modules.with(Bench::default())),
            changed: Arc::new(|| {}),
        });
        plugins.set_developer(true).unwrap();
        copy(&root.join("dist").join(&id), &plugins.dev_folder().join(&id));
        plugins.refresh_dev().unwrap();
        plugins.consent(&id).unwrap();
        plugins.serve_locally(Times { retry: Duration::ZERO, ..Times::default() });
        let address = IpAddr::from([127, 0, 0, 1]);
        let port = TcpListener::bind((address, 0)).unwrap().local_addr().unwrap().port();
        plugins.start_server(&id, Choice { address, port, with_app: false, telemetry: false }).unwrap();
        let host = format!("127.0.0.1:{port}");
        let mut phones: Vec<_> = (0..4).map(|_| phone(&plugins, &id, &host)).collect();
        for count in [4, 1] {
            phones.truncate(count);
            let mut one = |latest: Option<&str>| {
                // No more than may wait for one client.
                let (rounds, times) = (30, 60);
                let wish = match latest {
                    Some(latest) => json!({ "times": times, "latest": latest }),
                    None => json!({ "times": times }),
                };
                let begin = Instant::now();
                for _ in 0..rounds {
                    phones[0].send(Message::text(wish.to_string())).unwrap();
                    for phone in &mut phones {
                        while read(phone)["i"] != times {}
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                (begin.elapsed() - Duration::from_millis(40) * rounds).as_secs_f64() * 1e6 / f64::from(rounds * times)
            };
            let (all, newest) = (one(None), one(Some("frame")));
            println!("{kind:>6} {:>8} {all:>18.1} {newest:>18.1}", phones.len());
        }
    }
}
