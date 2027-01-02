//! A plugin's server, over real sockets and TLS: what gets in, and above all what
//! doesn't.

#![allow(clippy::unwrap_used)]

#[path = "phone/mod.rs"]
mod phone;

use phone::{Tls, secure, secure_as, trusting};
use sctoolbox_plugins::module::{Caller, Capability, EventSource, HostError, Module, Op, Risk, Sink, Text};
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::server::{PairState, Times};
use sctoolbox_plugins::store::{Choice, Config, PairProblem, ServerProblem};
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, PLAIN, TestKey, test_keys};
use sctoolbox_plugins::{Plugins, Session};
use serde_json::{Value as Json, json};
use std::any::Any;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const PAGE: &str = "var __plugin = (() => { let state = {}; let got = ''; let heard = 0; let error = '';
    const button = (label, work) => ({ t: 'button', p: { label, onPress: () => work().catch((e) => { error = e.kind }) }, c: [] });
    return { default: plain({
        start: () => {
            sct.listen('server', (batch) => { state = batch.at(-1) })
            sct.listen('telemetry', (batch) => { heard += batch.length })
            sct.listen('client', () => {}, null, (e) => { got = 'client:' + e.kind })
        },
        onMessage: (message, from) => { got = from + ':' + message },
        view: () => ({ t: 'view', p: {}, c: [
            { t: 'text', p: { value: [state.on, state.clients, state.telemetry, state.problem].join(' ') + ' | ' + got + ' | ' + error + ' | acts ' + state.actions }, c: [] },
            { t: 'text', p: { value: 'heard ' + (heard > 0) }, c: [] },
            button('start', () => sct.call('server.start')),
            button('stop', () => sct.call('server.stop')),
            button('pair', () => sct.call('server.pair')),
            button('allow', () => sct.call('server.allowActions', { allowed: true })),
            button('forbid', () => sct.call('server.allowActions', { allowed: false })),
            button('trigger', () => sct.call('telemetry.trigger', { action: 'v_lights' })),
            button('send', () => sct.call('server.send', { to: 'all', data: 'from the page' })),
            button('forget', async () => { heard = 0; error = '' }),
            button('post', () => sct.call('plugin.post', { to: 'server', message: 'hello' })),
        ] }) }) } })();";

const SERVER: &str = "var __plugin = (() => { return { default: () => {
    let heard = 0;
    const send = (to, data, latest) => sct.call('server.send', { to, data, latest });
    sct.listen('telemetry', (batch) => { heard += batch.length });
    sct.listen('message', (batch) => batch.forEach((each) => send('all', { posted: each.message, from: each.from })));
    sct.listen('client', (batch) => { for (const event of batch) {
        const { client, data } = event;
        if (event.type === 'join') send(client, { hello: client, view: sct.info.view });
        if (event.type === 'leave') sct.call('plugin.post', { to: 'page', message: 'left' });
        if (event.type !== 'message') continue;
        if (data.echo !== undefined) send(client, { echo: data.echo });
        if (data.all) send('all', { all: data.all });
        if (data.many) for (let i = 0; i < data.many; i++) send(client, { i, fill: 'x'.repeat(data.fill || 0) }, data.latest);
        if (data.hang) for (;;) ;
        if (data.heard) { send(client, { heard: heard > 0 }); heard = 0; }
        if (data.trigger) sct.call('telemetry.trigger', { action: 'v_lights', client: data.as || client }).then((press) => send(client, { press }), (e) => send(client, { kind: e.kind, message: e.message }));
        if (data.late) sct.call('app.sleep', { ms: data.late }).then(() => sct.call('telemetry.trigger', { action: 'v_lights', client })).catch((e) => send(client, { kind: e.kind }));
        if (data.start) sct.call('server.pair').catch((e) => send(client, e.kind));
    } });
} } })();";

/// The game's telemetry, as far as a plugin is concerned.
struct Telemetry(Arc<AtomicBool>);

impl Module for Telemetry {
    fn name(&self) -> &'static str {
        "telemetry"
    }
    fn capabilities(&self) -> Vec<Capability> {
        let plain = |name| Capability { name, describe: |_| Ok(Text::new("telemetry_read")), risk: |_| Risk::Medium };
        vec![plain("telemetry.read"), plain("telemetry.act")]
    }
    fn ops(&self) -> &'static [Op] {
        &[Op { name: "trigger", needs: Some("telemetry.act") }]
    }
    fn events(&self) -> &'static [EventSource] {
        &[EventSource { name: "telemetry", needs: Some("telemetry.read"), live: false }]
    }
    fn subscribe(&self, _: &str, _: &Json, _: &Caller, sink: Sink) -> Result<Box<dyn Any + Send>, HostError> {
        struct Ends(Arc<AtomicBool>);
        impl Drop for Ends {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let ended = Arc::new(AtomicBool::new(false));
        let own = ended.clone();
        std::thread::spawn(move || {
            while !own.load(Ordering::Relaxed) {
                sink.latest("frame", json!({ "speed": 1 }));
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Ok(Box::new(Ends(ended)))
    }
    /// The press it counts for.
    fn call(&self, _: &str, _: &Json, caller: &Caller) -> Result<Json, HostError> {
        let press = caller.press().ok_or_else(|| HostError::denied("nobody pressed"))?;
        self.0.store(true, Ordering::Relaxed);
        Ok(press.into())
    }
}

const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

struct Bench {
    folder: tempfile::TempDir,
    app: Arc<FakeApp>,
    plugins: Plugins,
    triggered: Arc<AtomicBool>,
}

fn quick() -> Times {
    Times { retry: Duration::ZERO, ..Times::default() }
}

fn files(folder: &std::path::Path, id: &str) {
    let json = json!({
        "id": id, "name": { "en": "Test" }, "description": { "en": "Test" }, "version": "1.0.0", "api": "1.0",
        "icon": "puzzle", "author": "test", "main": "main.js", "server": { "main": "server.js" },
        "capabilities": [{ "name": "server.listen" }, { "name": "telemetry.read" }, { "name": "telemetry.act" }],
    });
    let folder = folder.join("plugins/dev").join(id);
    std::fs::create_dir_all(folder.join("web/a")).unwrap();
    let write = |name: &str, data: &[u8]| std::fs::write(folder.join(name), data).unwrap();
    write("manifest.json", json.to_string().as_bytes());
    write("main.js", format!("{PLAIN}{PAGE}").as_bytes());
    write("server.js", SERVER.as_bytes());
    write("web/index.html", format!("<h1>{id}</h1>").as_bytes());
    write("web/a/b.js", b"0123456789");
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/hostname", folder.join("web/link.txt")).unwrap();
}

fn open(folder: &std::path::Path, app: &Arc<FakeApp>, triggered: &Arc<AtomicBool>, times: Times) -> Plugins {
    let triggered = triggered.clone();
    let plugins = Plugins::open(Config {
        folder: folder.join("plugins"),
        bundled: None,
        app: app.clone(),
        http: Arc::new(FakeWeb::default()),
        elevate: Arc::new(NoElevation),
        keys: test_keys(&TestKey::new(1), &TestKey::new(2)),
        base: "https://plugins.example.org".into(),
        only: None,
        extend: Box::new(|modules| modules.with(Telemetry(triggered))),
        changed: Arc::new(|| {}),
    });
    plugins.serve_locally(times);
    plugins
}

fn bench_with(times: Times, ids: &[&str]) -> Bench {
    let (folder, app, triggered) = (tempfile::tempdir().unwrap(), Arc::<FakeApp>::default(), Arc::default());
    ids.iter().for_each(|id| files(folder.path(), id));
    let plugins = open(folder.path(), &app, &triggered, times);
    plugins.set_developer(true).unwrap();
    ids.iter().for_each(|id| plugins.consent(id).unwrap());
    Bench { folder, app, plugins, triggered }
}

fn bench() -> Bench {
    bench_with(quick(), &["test"])
}

/// A port that is free right now.
fn port(address: IpAddr) -> u16 {
    TcpListener::bind((address, 0)).unwrap().local_addr().unwrap().port()
}

impl Bench {
    fn start_as(&self, id: &str, address: IpAddr, with_app: bool, telemetry: bool) -> SocketAddr {
        let choice = Choice { address, port: port(address), with_app, telemetry };
        self.plugins.start_server(id, choice).unwrap();
        SocketAddr::new(address, choice.port)
    }

    fn start(&self) -> SocketAddr {
        self.start_as("test", HERE, false, true)
    }

    fn item(&self, id: &str) -> sctoolbox_plugins::store::ServerItem {
        self.plugins.list().into_iter().find(|item| item.id == id).unwrap().server.unwrap()
    }

    /// A device's cookie.
    fn paired(&self, id: &str, at: SocketAddr) -> String {
        let pairing = self.plugins.pair(id).unwrap();
        let answer = pair(at, &json!({ "code": pairing.digits }));
        assert_eq!(answer.status, 200, "{answer:?}");
        assert!(matches!(pairing.state(), PairState::Paired(_)));
        answer.cookie().unwrap()
    }
}

#[derive(Debug)]
struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }

    fn cookie(&self) -> Option<String> {
        Some(self.header("set-cookie")?.split(';').next()?.to_string())
    }
}

fn exchange(stream: TcpStream, request: &str) -> Answer {
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    exchange_over(secure(stream), request)
}

fn exchange_over(mut stream: impl Read + Write, request: &str) -> Answer {
    let _ = stream.write_all(request.as_bytes());
    let mut all = Vec::new();
    let _ = stream.read_to_end(&mut all);
    let all = String::from_utf8_lossy(&all).into_owned();
    let (head, body) = all.split_once("\r\n\r\n").unwrap_or((&all, ""));
    let status = head.split(' ').nth(1).and_then(|status| status.parse().ok()).unwrap_or_default();
    Answer { status, head: head.into(), body: body.into() }
}

fn raw(at: SocketAddr, request: &str) -> Answer {
    exchange(TcpStream::connect(at).unwrap(), request)
}

/// Without TLS, as a phone comes from the QR code.
fn open_air(at: SocketAddr, request: &str) -> Answer {
    let stream = TcpStream::connect(at).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    exchange_over(stream, request)
}

fn get(at: SocketAddr, path: &str, cookie: &str) -> Answer {
    raw(at, &format!("GET {path} HTTP/1.1\r\nHost: {at}\r\nCookie: {cookie}\r\n\r\n"))
}

fn post(at: SocketAddr, headers: &str, body: &str) -> Answer {
    raw(at, &format!("POST /~/pair HTTP/1.1\r\nHost: {at}\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len()))
}

fn pair(at: SocketAddr, body: &Json) -> Answer {
    post(at, &format!("Origin: https://{at}\r\nContent-Type: application/json\r\n"), &body.to_string())
}

type Socket = WebSocket<Tls>;

fn socket_as(at: SocketAddr, origin: Option<&str>, cookie: &str) -> Result<Socket, String> {
    let stream = TcpStream::connect(at).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut request = format!("wss://{at}/~/socket").into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert("Cookie", cookie.parse().unwrap());
    if let Some(origin) = origin {
        headers.insert("Origin", origin.parse().unwrap());
    }
    tungstenite::client(request, secure(stream)).map(|(socket, _)| socket).map_err(|error| error.to_string())
}

fn socket(at: SocketAddr, cookie: &str) -> Result<Socket, String> {
    socket_as(at, Some(&format!("https://{at}")), cookie)
}

/// The next message that is the script's.
fn next(socket: &mut Socket) -> Json {
    loop {
        match socket.read().unwrap() {
            Message::Text(text) if !text.starts_with('~') => return serde_json::from_str(&text).unwrap(),
            Message::Close(frame) => panic!("closed: {frame:?}"),
            _ => {}
        }
    }
}

/// As the page does, with its time: here one that has not come yet counts as now.
fn say(socket: &mut Socket, data: &Json) {
    socket.send(Message::text(format!("{} {data}", u32::MAX))).unwrap();
}

/// What the app says of itself: its time, and which page it has.
fn pulse(socket: &mut Socket) -> (u64, String) {
    loop {
        if let Message::Text(text) = socket.read().unwrap()
            && let Some(pulse) = text.strip_prefix('~')
        {
            let (time, page) = pulse.split_once(' ').unwrap();
            return (time.parse().unwrap(), page.into());
        }
    }
}

/// What the server closes it with.
fn closed(socket: &mut Socket) -> u16 {
    loop {
        match socket.read() {
            Ok(Message::Close(Some(frame))) => return frame.code.into(),
            Ok(_) => {}
            Err(_) => return 0,
        }
    }
}

fn until(what: &str, holds: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !holds() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn shows(page: &Session, text: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    while !page.page().is_some_and(|page| page.outline().contains(text)) {
        assert!(Instant::now() < end, "no {text:?}: {:?} {:?}", page.page().map(|page| page.outline()), page.log());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn press(page: &Session, label: &str, pressed: bool) {
    let shown = page.page().unwrap();
    let handler = shown.find(&|node| node.text("label") == label).unwrap().handler("onPress").unwrap();
    page.press(handler, Vec::new(), pressed);
}

#[test]
fn a_paired_device_gets_the_page_and_talks_to_the_script() {
    let bench = bench();
    let at = bench.start();
    assert_eq!(bench.item("test").on, Some(format!("http://{at}")));
    let cookie = bench.paired("test", at);

    let page = get(at, "/", &cookie);
    assert_eq!((page.status, page.body.as_str()), (200, "<h1>test</h1>"));
    assert_eq!(page.header("content-type"), Some("text/html; charset=utf-8"));
    let policy = page.header("content-security-policy").unwrap();
    assert!(policy.contains(&format!("connect-src 'self' wss://{at};")), "{policy}");
    for (name, value) in
        [("x-content-type-options", "nosniff"), ("referrer-policy", "no-referrer"), ("cache-control", "no-store")]
    {
        assert_eq!(page.header(name), Some(value));
    }
    // It would take away the way past the warning.
    assert!(!page.head.contains("access-control") && !page.head.contains("strict-transport"));
    assert_eq!(get(at, "/a/b.js?v=1", &cookie).body, "0123456789");
    let head = raw(at, &format!("HEAD /a/b.js HTTP/1.1\r\nHost: {at}\r\nCookie: {cookie}\r\n\r\n"));
    assert_eq!((head.status, head.body.as_str(), head.header("content-length")), (200, "", Some("10")));
    let part = raw(at, &format!("GET /a/b.js HTTP/1.1\r\nHost: {at}\r\nCookie: {cookie}\r\nRange: bytes=2-4\r\n\r\n"));
    assert_eq!((part.status, part.body.as_str(), part.header("content-range")), (206, "234", Some("bytes 2-4/10")));
    let language: Json = serde_json::from_str(&get(at, "/~/language.json", &cookie).body).unwrap();
    assert_eq!(language["locale"], "en");

    let mut one = socket(at, &cookie).unwrap();
    let hello = next(&mut one);
    assert_eq!(hello["view"], "server");
    say(&mut one, &json!({ "echo": { "a": [1, "ä"] } }));
    assert_eq!(next(&mut one), json!({ "echo": { "a": [1, "ä"] } }));
    let mut other = socket(at, &cookie).unwrap();
    assert_ne!(next(&mut other)["hello"], hello["hello"]);
    say(&mut other, &json!({ "all": "both" }));
    assert_eq!((next(&mut one), next(&mut other)), (json!({ "all": "both" }), json!({ "all": "both" })));
    assert_eq!(bench.item("test").clients, 2);
    // In the order they were sent, all of them.
    say(&mut one, &json!({ "many": 60 }));
    (0..60).for_each(|i| assert_eq!(next(&mut one)["i"], i));
    drop(one);
    until("one is left", || bench.item("test").clients == 1);
}

#[test]
fn only_this_address_and_origin_count() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let asks = |head: &str| raw(at, &format!("{head}Cookie: {cookie}\r\n\r\n")).status;
    let port = at.port();
    assert_eq!(asks(&format!("GET / HTTP/1.1\r\nHost: {at}\r\n")), 200);
    for host in
        ["evil.example", &format!("evil.example:{port}"), &format!("localhost:{port}"), "127.0.0.1", "127.0.0.1:1", ""]
    {
        assert_eq!(asks(&format!("GET / HTTP/1.1\r\nHost: {host}\r\n")), 421, "{host}");
    }
    assert!([400, 421].contains(&asks("GET / HTTP/1.1\r\n")));
    assert!([400, 421].contains(&asks(&format!("GET / HTTP/1.1\r\nHost: {at}\r\nHost: evil.example\r\n"))));
    assert_eq!(asks(&format!("GET http://evil.example/ HTTP/1.1\r\nHost: {at}\r\n")), 421);

    let from = |origin: &str| asks(&format!("GET / HTTP/1.1\r\nHost: {at}\r\nOrigin: {origin}\r\n"));
    assert_eq!(from(&format!("https://{at}")), 200);
    for origin in [
        "null",
        "http://evil.example",
        &format!("http://{at}"),
        "https://127.0.0.1:1",
        &format!("https://localhost:{port}"),
    ] {
        assert_eq!(from(origin), 403, "{origin}");
        assert!(socket_as(at, Some(origin), &cookie).unwrap_err().contains("403"), "{origin}");
    }
    assert!(socket_as(at, None, &cookie).unwrap_err().contains("403"));

    for method in ["OPTIONS", "PUT", "DELETE", "POST", "PATCH"] {
        let answer =
            raw(at, &format!("{method} / HTTP/1.1\r\nHost: {at}\r\nCookie: {cookie}\r\nContent-Length: 0\r\n\r\n"));
        assert_eq!(answer.status, 405, "{method}");
        assert!(!answer.head.contains("access-control"));
    }
    let preflight = format!(
        "OPTIONS /~/pair HTTP/1.1\r\nHost: {at}\r\nOrigin: http://evil.example\r\nAccess-Control-Request-Method: POST\r\n\r\n"
    );
    assert_eq!(raw(at, &preflight).status, 403);
}

#[test]
fn an_ipv6_address_has_one_form() {
    let bench = bench();
    let here: IpAddr = "::1".parse().unwrap();
    if TcpListener::bind((here, 0)).is_err() || !bench.plugins.networks().iter().any(|own| own.address == here) {
        eprintln!("no IPv6 here");
        return;
    }
    let at = bench.start_as("test", here, false, true);
    assert_eq!(bench.item("test").on, Some(format!("http://[::1]:{}", at.port())));
    let cookie = bench.paired("test", at);
    let page = get(at, "/", &cookie);
    assert_eq!(page.status, 200);
    // No browser reads such an address in a policy.
    assert!(page.header("content-security-policy").unwrap().contains("connect-src 'self';"));
    assert!(next(&mut socket(at, &cookie).unwrap())["hello"].is_number());
    for host in [
        format!("::1:{}", at.port()),
        format!("[0:0:0:0:0:0:0:1]:{}", at.port()),
        format!("[::1%25lo]:{}", at.port()),
        "[::1]".into(),
    ] {
        let answer = raw(at, &format!("GET / HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n\r\n"));
        assert!([400, 421].contains(&answer.status), "{host} {answer:?}");
    }
    assert!(socket_as(at, Some(&format!("https://[0::1]:{}", at.port())), &cookie).is_err());
}

#[test]
fn without_tls_there_is_only_the_way_to_it() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let pairing = bench.plugins.pair("test").unwrap();
    let asks = |line: &str, more: &str| open_air(at, &format!("{line} HTTP/1.1\r\nHost: {at}\r\n{more}\r\n"));
    let iphone = "User-Agent: Mozilla/5.0 (iPhone) Version/18.0 Mobile Safari/604.1\r\n";
    for path in ["/", "/~/"] {
        for more in [iphone.to_string(), format!("{iphone}Cookie: {cookie}\r\n")] {
            let page = asks(&format!("GET {path}"), &more);
            assert_eq!(page.status, 200);
            assert!(page.body.contains(&format!("href=\"https://{at}/\"")), "{page:?}");
            assert!(page.body.contains("<p class=\"own\">Tap &quot;Show Details&quot;"), "{page:?}");
            // Nothing of the plugin, and no secret.
            assert!(!page.body.contains("<h1>test") && !page.body.contains("{"), "{page:?}");
            assert!(
                !page.body.contains(&pairing.digits) && !page.body.contains(pairing.url.split_once('#').unwrap().1)
            );
            assert!(page.cookie().is_none() && !page.head.contains("strict-transport"));
            assert!(page.header("content-security-policy").unwrap().starts_with("default-src 'none'"));
        }
    }
    assert!(
        asks("GET /", "User-Agent: Chrome/140 Mobile\r\n").body.contains("<p class=\"own\">Tap &quot;Advanced&quot;")
    );
    for (path, kind) in [("/~/landing.js", "text/javascript"), ("/~/landing.css", "text/css")] {
        let file = asks(&format!("GET {path}"), "");
        assert!(file.status == 200 && file.header("content-type").unwrap().starts_with(kind));
    }
    let all = format!("Cookie: {cookie}\r\nOrigin: http://{at}\r\n");
    for path in ["/index.html", "/a/b.js", "/~/pair.js", "/~/language.json", "/~/socket", "/~/stream", "/main.js"] {
        assert_eq!(asks(&format!("GET {path}"), &all).status, 404, "{path}");
    }
    let body = json!({ "code": pairing.digits }).to_string();
    let tries = format!(
        "POST /~/pair HTTP/1.1\r\nHost: {at}\r\n{all}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    assert_eq!(open_air(at, &tries).status, 405);
    assert_eq!(pairing.state(), PairState::Waiting);
    assert_eq!(asks("GET /", "Origin: http://evil.example\r\n").status, 403);
    assert_eq!(open_air(at, "GET / HTTP/1.1\r\nHost: evil.example\r\n\r\n").status, 421);
}

#[test]
fn all_servers_have_one_certificate() {
    let bench = bench_with(quick(), &["one", "two"]);
    assert_eq!(bench.item("one").certificate, None);
    let (one, two) = (bench.start_as("one", HERE, false, true), bench.start_as("two", HERE, false, true));
    let file = bench.folder.path().join("plugins/certificate.json");
    let print = bench.item("one").certificate.unwrap();
    assert_eq!(bench.item("two").certificate.as_ref(), Some(&print));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let asks = |at: SocketAddr, config: &Arc<rustls::ClientConfig>| {
        let stream = secure_as(TcpStream::connect(at).unwrap(), config);
        exchange_over(stream, &format!("GET / HTTP/1.1\r\nHost: {at}\r\n\r\n")).status
    };
    // Who trusts just this one gets in at both, its address and purpose checked;
    // who trusts others doesn't.
    let mine = trusting(Some(&file));
    assert_eq!((asks(one, &mine), asks(two, &mine)), (200, 200));
    assert_eq!(asks(one, &trusting(None)), 0);
    // The one that goes past the warning sees the same page.
    assert_eq!(get(one, "/", "").status, 200);

    // Kept over a start of the app.
    drop(bench.plugins);
    until("they are gone", || TcpStream::connect(one).is_err());
    let plugins = open(bench.folder.path(), &bench.app, &bench.triggered, quick());
    let choice = Choice { address: HERE, port: one.port(), with_app: false, telemetry: false };
    plugins.start_server("one", choice).unwrap();
    assert_eq!(asks(one, &mine), 200);

    // Another, for a server that is on already.
    let cookie = {
        let pairing = plugins.pair("one").unwrap();
        pair(one, &json!({ "code": pairing.digits })).cookie().unwrap()
    };
    let mut phone = socket(one, &cookie).unwrap();
    plugins.renew_certificate().unwrap();
    assert_eq!(closed(&mut phone), 4001);
    assert_eq!((asks(one, &mine), asks(one, &trusting(Some(&file)))), (0, 200));
    assert_ne!(plugins.list()[0].server.as_ref().unwrap().certificate.as_ref(), Some(&print));
    // The device is still known.
    assert_eq!(get(one, "/", &cookie).body, "<h1>one</h1>");
}

/// What a page has that opens no socket.
struct Stream {
    tls: Tls,
    read: String,
    at: SocketAddr,
    cookie: String,
    client: String,
}

fn ask(at: SocketAddr, path: &str, origin: &str, cookie: &str, body: &str) -> String {
    let length = body.len();
    format!(
        "POST {path} HTTP/1.1\r\nHost: {at}\r\nOrigin: {origin}\r\nCookie: {cookie}\r\nContent-Length: {length}\r\n\r\n{body}"
    )
}

impl Stream {
    fn open(at: SocketAddr, cookie: &str) -> Self {
        let stream = TcpStream::connect(at).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut tls = secure(stream);
        tls.write_all(ask(at, "/~/stream", &format!("https://{at}"), cookie, "").as_bytes()).unwrap();
        let mut own = Self { tls, read: String::new(), at, cookie: cookie.into(), client: String::new() };
        let opened = own.event().unwrap();
        own.client = opened.strip_prefix("event: open\ndata: ").unwrap().into();
        own
    }

    /// The next, of whatever kind; `None` at the end.
    fn event(&mut self) -> Option<String> {
        loop {
            // The head and the lengths of the chunks are not looked at.
            if let Some((event, rest)) = self.read.split_once("\n\n") {
                let begin = ["event: ", "data: ", ":"].iter().filter_map(|name| event.find(name)).min().unwrap();
                let head = event.find("text/event-stream\r\n").map_or(0, |_| event.find("\r\n\r\n").unwrap());
                let event = if head > 0 { &event[head..] } else { &event[begin..] };
                let begin = event.find("event: ").or(event.find("data: ")).or(event.find(':')).unwrap();
                let (event, rest) = (event[begin..].to_string(), rest.to_string());
                self.read = rest;
                return Some(event);
            }
            let mut more = [0; 4096];
            match self.tls.read(&mut more) {
                Ok(count @ 1..) => self.read.push_str(std::str::from_utf8(&more[..count]).unwrap()),
                _ => return None,
            }
        }
    }

    fn next(&mut self) -> Json {
        loop {
            let event = self.event().unwrap();
            if let Some(data) = event.strip_prefix("data: ") {
                return serde_json::from_str(data).unwrap();
            }
            assert!(event.starts_with("event: pulse\n"), "{event}");
        }
    }

    fn say(&self, body: &str) -> u16 {
        let path = format!("/~/say/{}", self.client);
        // Its connection stays open for more; this one asks to end it.
        let request = ask(self.at, &path, &format!("https://{}", self.at), &self.cookie, body);
        raw(self.at, &request.replacen("\r\n", "\r\nConnection: close\r\n", 1)).status
    }

    fn closed(mut self) -> String {
        std::iter::from_fn(|| self.event())
            .find_map(|event| Some(event.strip_prefix("event: close\ndata: ")?.to_string()))
            .unwrap_or_default()
    }
}

#[test]
fn a_page_without_a_socket_has_a_stream() {
    let bench = bench();
    let at = bench.start();
    let (cookie, other) = (bench.paired("test", at), bench.paired("test", at));
    let origin = format!("https://{at}");
    assert_eq!(raw(at, &ask(at, "/~/stream", &origin, "", "")).status, 401);
    assert_eq!(raw(at, &ask(at, "/~/stream", &format!("http://{at}"), &cookie, "")).status, 403);
    assert_eq!(get(at, "/~/stream", &cookie).status, 403);

    let mut phone = Stream::open(at, &cookie);
    assert_eq!(phone.next()["hello"].to_string(), phone.client);
    until("it counts", || bench.item("test").clients == 1);
    assert_eq!(phone.say("{\"echo\":1}\n{\"echo\":\"zwei ä\"}"), 204);
    assert_eq!((phone.next(), phone.next()), (json!({ "echo": 1 }), json!({ "echo": "zwei ä" })));
    assert_eq!(phone.say(""), 204);
    let mut beside = socket(at, &other).unwrap();
    next(&mut beside);
    say(&mut beside, &json!({ "all": "both" }));
    assert_eq!((phone.next(), next(&mut beside)), (json!({ "all": "both" }), json!({ "all": "both" })));
    assert_eq!(phone.say("{\"many\":60}"), 204);
    (0..60).for_each(|i| assert_eq!(phone.next()["i"], i));

    // Nobody else speaks for it.
    let path = format!("/~/say/{}", phone.client);
    assert_eq!(raw(at, &ask(at, &path, &origin, &other, "{\"echo\":1}")).status, 410);
    assert_eq!(raw(at, &ask(at, &path, &origin, "", "{\"echo\":1}")).status, 401);
    assert_eq!(raw(at, &ask(at, &path, "https://evil.example", &cookie, "{\"echo\":1}")).status, 403);
    for odd in ["/~/say/", "/~/say/x", "/~/say/999999"] {
        assert_eq!(raw(at, &ask(at, odd, &origin, &cookie, "1")).status, 410, "{odd}");
    }

    // The same limits, and the same reasons.
    assert_eq!(phone.say("{nonsense"), 204);
    assert_eq!(phone.closed(), "4005");
    let large = Stream::open(at, &cookie);
    large.say(&format!("{{\"echo\":\"{}\"}}", "x".repeat(17_000)));
    assert_eq!(large.closed(), "4002");
    let huge = Stream::open(at, &cookie);
    huge.say(&"1\n".repeat(50_000));
    assert_eq!(huge.closed(), "4002");
    let held: Vec<_> = (0..4).map(|_| Stream::open(at, &cookie)).collect();
    assert_eq!(raw(at, &ask(at, "/~/stream", &origin, &cookie, "")).status, 429);
    drop(held);
    until("they left", || bench.item("test").clients == 1);

    let gone = Stream::open(at, &other);
    let device = bench.item("test").saved.devices[1].id.clone();
    bench.plugins.revoke("test", &device).unwrap();
    assert_eq!(gone.closed(), "4001");
}

#[test]
fn a_stream_lasts_and_ends_with_its_page() {
    let times = Times {
        ping: Duration::from_millis(100),
        silent: Duration::from_millis(600),
        request: Duration::from_millis(300),
        head: Duration::from_millis(400),
        ..quick()
    };
    let bench = bench_with(times, &["test"]);
    let at = bench.start();
    let cookie = bench.paired("test", at);
    // Longer than any request may take, as long as it says something.
    let mut lively = Stream::open(at, &cookie);
    let silent = Stream::open(at, &cookie);
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_millis(1_500) {
        let event = lively.event().unwrap();
        assert!(!event.starts_with("event: close"), "{event}");
        if event.starts_with("event: pulse\n") {
            assert_eq!(lively.say(""), 204);
        }
    }
    assert_eq!(silent.closed(), "4004");
    assert_eq!(bench.item("test").clients, 1);

    // What is said again and again keeps its connection, but not for ever.
    let (path, origin) = (format!("/~/say/{}", lively.client), format!("https://{at}"));
    let mut keeps = secure(TcpStream::connect(at).unwrap());
    let request = ask(at, &path, &origin, &cookie, "");
    for _ in 0..2 {
        keeps.write_all(request.as_bytes()).unwrap();
        let mut answer = [0; 2048];
        let count = keeps.read(&mut answer).unwrap();
        assert!(answer[..count].starts_with(b"HTTP/1.1 204"));
    }
    let begun = Instant::now();
    let _ = keeps.read_to_end(&mut Vec::new());
    assert!(begun.elapsed() < Duration::from_secs(2));
}

#[test]
fn an_unpaired_device_gets_the_pairing_page_and_nothing_else() {
    let bench = bench();
    let at = bench.start();
    for cookie in ["", "sct-test=", "sct-test=abc", "sct-test"] {
        let page = get(at, "/", cookie);
        assert!(
            page.status == 200 && page.body.contains("Pair this device") && !page.body.contains("<h1>test"),
            "{page:?}"
        );
        for path in ["/index.html", "/a/b.js", "/nothing", "/~/language.json", "/main.js"] {
            assert_eq!(get(at, path, cookie).status, 401, "{path}");
        }
        assert!(socket(at, cookie).unwrap_err().contains("401"));
    }
    assert_eq!(get(at, "/~/pair.js", "").header("content-type"), Some("text/javascript; charset=utf-8"));
}

#[test]
fn no_path_leads_out_of_the_page() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let paths = [
        "/../main.js",
        "/..%2fmain.js",
        "/%2e%2e/main.js",
        "/a/../../manifest.json",
        "/a/%2e%2e/b.js",
        "/..\\main.js",
        "/%00",
        "/index.html%00.js",
        "//index.html",
        "/a//b.js",
        "/a/",
        "/a",
        "/.",
        "/..",
        "/./index.html",
        "/C:/Windows/win.ini",
        "/etc/passwd",
        "//etc/passwd",
        "/main.js",
        "/manifest.json",
        "/server.js",
        "/link.txt",
        "/%61/b.js",
        "/INDEX.HTML",
        "/~/../index.html",
        "/~",
        "/~/x",
    ];
    for path in paths {
        let status = get(at, path, &cookie).status;
        assert!([400, 404].contains(&status), "{path} {status}");
    }
}

#[test]
fn a_code_lets_in_one_device_once() {
    let bench = bench();
    let at = bench.start();
    let problem = |answer: Answer| {
        assert!(answer.cookie().is_none());
        (answer.status, serde_json::from_str::<Json>(&answer.body).unwrap()["problem"].as_str().unwrap().to_string())
    };
    // Nobody opened the dialog.
    assert_eq!(problem(pair(at, &json!({ "code": "123456" }))), (403, "closed".into()));

    // The secret of the QR code, which is in the part no browser sends.
    let pairing = bench.plugins.pair("test").unwrap();
    let (address, secret) = pairing.url.split_once('#').unwrap();
    assert_eq!((address, secret.len()), (format!("http://{at}/~/").as_str(), 22));
    assert!(!pairing.wrong() && pairing.left() > Duration::from_secs(100));
    assert_eq!(pair(at, &json!({ "secret": secret })).status, 200);
    assert_eq!(problem(pair(at, &json!({ "secret": secret }))), (403, "closed".into()));
    assert_eq!(problem(pair(at, &json!({ "code": pairing.digits }))), (403, "closed".into()));

    // Two at once.
    let pairing = bench.plugins.pair("test").unwrap();
    let body = json!({ "code": pairing.digits });
    let statuses = std::thread::scope(|scope| {
        let all: Vec<_> = (0..6).map(|_| scope.spawn(|| pair(at, &body).status)).collect();
        all.into_iter().map(|each| each.join().unwrap()).collect::<Vec<_>>()
    });
    assert_eq!(statuses.iter().filter(|status| **status == 200).count(), 1, "{statuses:?}");

    // The dialog was closed.
    let pairing = bench.plugins.pair("test").unwrap();
    let digits = pairing.digits.clone();
    drop(pairing);
    assert_eq!(problem(pair(at, &json!({ "code": digits }))), (403, "closed".into()));
    // Another dialog: the code of the one before is gone, and it can't end this one.
    let (old, new) = (bench.plugins.pair("test").unwrap(), bench.plugins.pair("test").unwrap());
    drop(old);
    assert_eq!(new.state(), PairState::Waiting);
    assert_eq!(pair(at, &json!({ "code": new.digits })).status, 200);
    assert_eq!(bench.item("test").saved.devices.len(), 3);
}

#[test]
fn guessing_ends_the_code() {
    let bench = bench();
    let at = bench.start();
    let pairing = bench.plugins.pair("test").unwrap();
    let wrong = if pairing.digits == "000000" { "000001" } else { "000000" };
    for i in 0..5 {
        assert_eq!(pairing.state(), PairState::Waiting, "{i}");
        let given = if i % 2 == 0 { json!({ "code": wrong }) } else { json!({ "secret": "nonsense" }) };
        assert_eq!(pair(at, &given).status, 403);
        assert!(pairing.wrong());
    }
    assert_eq!(pairing.state(), PairState::Guessed);
    assert_eq!(pair(at, &json!({ "code": pairing.digits })).status, 403);
    assert!(bench.item("test").saved.devices.is_empty());

    // What isn't a try at all isn't counted.
    let pairing = bench.plugins.pair("test").unwrap();
    let (own, kind) = (format!("Origin: https://{at}\r\n"), "Content-Type: application/json\r\n");
    let body = json!({ "code": pairing.digits }).to_string();
    assert_eq!(post(at, kind, &body).status, 403);
    assert_eq!(post(at, &format!("Origin: http://evil.example\r\n{kind}"), &body).status, 403);
    assert_eq!(post(at, &own, &body).status, 415);
    assert_eq!(post(at, &format!("{own}Content-Type: text/plain\r\n"), &body).status, 415);
    for bad in ["", "{}", "[]", "{\"code\":1}", "{\"code\":\"1\",\"secret\":\"2\"}", &" ".repeat(300)] {
        assert_eq!(post(at, &format!("{own}{kind}"), bad).status, 400, "{bad}");
    }
    assert!(!pairing.wrong() && pairing.state() == PairState::Waiting);
    assert_eq!(pair(at, &json!({ "code": pairing.digits })).status, 200);
}

#[test]
fn an_address_tries_once_a_second_and_codes_get_old() {
    let bench = bench_with(Times { code: Duration::from_millis(1_500), ..Times::default() }, &["test"]);
    let at = bench.start();
    let pairing = bench.plugins.pair("test").unwrap();
    let statuses: Vec<_> = (0..4).map(|_| pair(at, &json!({ "code": "nonsense" })).status).collect();
    assert_eq!(statuses, [403, 429, 429, 429]);
    // Another device isn't kept out by that.
    let body = json!({ "code": "nonsense" }).to_string();
    let request = format!(
        "POST /~/pair HTTP/1.1\r\nHost: {at}\r\nOrigin: https://{at}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    assert_eq!(exchange(from([127, 0, 0, 3], at).unwrap(), &request).status, 403);
    std::thread::sleep(Duration::from_millis(1_600));
    assert_eq!(pairing.state(), PairState::Expired);
    assert_eq!(pair(at, &json!({ "code": pairing.digits })).status, 403);
}

/// A connection from another address of this computer.
fn from(source: [u8; 4], at: SocketAddr) -> std::io::Result<TcpStream> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    socket.bind(&SocketAddr::from((source, 0)).into())?;
    socket.connect(&at.into())?;
    Ok(socket.into())
}

#[test]
fn who_isnt_nearby_hears_nothing() {
    let bench = bench();
    let at = bench.start();
    // Stands in for any address outside of private networks.
    let far = from([127, 0, 0, 2], at).unwrap();
    let answer = exchange(far, &format!("GET / HTTP/1.1\r\nHost: {at}\r\n\r\n"));
    assert_eq!((answer.status, answer.head.as_str()), (0, ""));
}

#[test]
fn two_plugins_share_an_address_but_no_devices() {
    let bench = bench_with(quick(), &["one", "two"]);
    let (one, two) = (bench.start_as("one", HERE, false, true), bench.start_as("two", HERE, false, true));
    let (of_one, of_two) = (bench.paired("one", one), bench.paired("two", two));
    assert!(of_one.starts_with("sct-one=") && of_two.starts_with("sct-two="));
    // A browser sends both to both.
    let both = format!("{of_one}; {of_two}");
    assert_eq!(
        (get(one, "/", &both).body.as_str(), get(two, "/", &both).body.as_str()),
        ("<h1>one</h1>", "<h1>two</h1>")
    );
    assert!(socket(one, &both).is_ok() && socket(two, &both).is_ok());
    // One's token under the other's name.
    let token = of_one.split_once('=').unwrap().1;
    for cookie in [of_one.clone(), format!("sct-two={token}")] {
        assert!(get(two, "/", &cookie).body.contains("Pair this device"));
        assert!(socket(two, &cookie).is_err());
    }
    // A page of one can't reach the other, though it sends the cookies.
    assert!(socket_as(two, Some(&format!("https://{one}")), &both).is_err());
    // Nor does a wrong cookie of the same name, set by a third, lock it out.
    assert_eq!(get(one, "/", &format!("sct-one=other; {both}")).body, "<h1>one</h1>");
}

#[test]
fn a_revoked_device_is_out_at_once() {
    let bench = bench();
    let at = bench.start();
    let (cookie, stays) = (bench.paired("test", at), bench.paired("test", at));
    let (mut gone, mut here) = (socket(at, &cookie).unwrap(), socket(at, &stays).unwrap());
    next(&mut gone);
    next(&mut here);
    let device = bench.item("test").saved.devices[0].id.clone();
    bench.plugins.revoke("test", &device).unwrap();
    assert_eq!(closed(&mut gone), 4001);
    assert!(get(at, "/", &cookie).body.contains("Pair this device"));
    assert!(socket(at, &cookie).is_err());
    say(&mut here, &json!({ "echo": 1 }));
    assert_eq!(next(&mut here), json!({ "echo": 1 }));
    assert_eq!(bench.item("test").saved.devices.len(), 1);

    // Paired again, a device takes its own place.
    let pairing = bench.plugins.pair("test").unwrap();
    let body = json!({ "code": pairing.digits }).to_string();
    let headers = format!("Origin: https://{at}\r\nContent-Type: application/json\r\nCookie: {stays}\r\n");
    let again = post(at, &headers, &body).cookie().unwrap();
    assert_eq!(closed(&mut here), 4001);
    assert!(get(at, "/a/b.js", &stays).status == 401 && get(at, "/a/b.js", &again).status == 200);
    assert_eq!(bench.item("test").saved.devices.len(), 1);
}

#[test]
fn there_is_an_end_to_devices() {
    let bench = bench();
    let at = bench.start();
    (0..16).for_each(|_| drop(bench.paired("test", at)));
    assert_eq!(bench.plugins.pair("test").err(), Some(PairProblem::Full));
}

#[test]
fn only_hashes_are_kept() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let pairing = bench.plugins.pair("test").unwrap();
    let saved = std::fs::read_to_string(bench.folder.path().join("plugins/plugins.json")).unwrap();
    let token = cookie.split_once('=').unwrap().1;
    assert_eq!(token.len(), 43);
    assert!(saved.contains("\"hash\"") && !saved.contains(token) && !saved.contains(&pairing.digits));
    let whole = pair(at, &json!({ "code": pairing.digits }));
    let set = whole.header("set-cookie").unwrap();
    assert!(
        set.contains("; Secure")
            && set.contains("; HttpOnly")
            && set.contains("; SameSite=Lax")
            && set.contains("; Path=/"),
        "{set}"
    );
}

#[test]
fn a_device_nobody_uses_is_forgotten() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    drop(bench.plugins);
    let file = bench.folder.path().join("plugins/plugins.json");
    let mut saved: Json = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let device = &mut saved["plugins"]["test"]["server"]["devices"][0];
    device["last"] = json!(device["last"].as_u64().unwrap() - 91 * 24 * 60 * 60);
    std::fs::write(&file, saved.to_string()).unwrap();
    let plugins = open(bench.folder.path(), &bench.app, &bench.triggered, quick());
    plugins.start_server("test", Choice { address: HERE, port: at.port(), with_app: false, telemetry: false }).unwrap();
    assert!(get(at, "/", &cookie).body.contains("Pair this device"));
}

#[test]
fn slow_and_large_requests_end() {
    let times = Times { head: Duration::from_millis(300), request: Duration::from_secs(2), ..quick() };
    let bench = bench_with(times, &["test"]);
    let at = bench.start();
    let begun = Instant::now();
    let slow = exchange(TcpStream::connect(at).unwrap(), &format!("GET / HTTP/1.1\r\nHost: {at}\r\n"));
    assert!([0, 408].contains(&slow.status) && begun.elapsed() < Duration::from_secs(2), "{slow:?}");
    assert_eq!(raw(at, "").status, 0);
    assert!(begun.elapsed() < Duration::from_secs(3));
    // A handshake that stops, and one that never begins.
    for begins in [&b"\x16\x03\x01"[..], b""] {
        let begun = Instant::now();
        let mut stream = TcpStream::connect(at).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream.write_all(begins).unwrap();
        let _ = stream.read_to_end(&mut Vec::new());
        assert!(begun.elapsed() < Duration::from_secs(2), "{begins:?}");
    }
    // A body that doesn't come.
    let body = format!(
        "POST /~/pair HTTP/1.1\r\nHost: {at}\r\nOrigin: https://{at}\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n"
    );
    assert_eq!(raw(at, &body).status, 400);
    let large = raw(at, &format!("GET / HTTP/1.1\r\nHost: {at}\r\nX: {}\r\n\r\n", "x".repeat(20_000)));
    assert!([0, 431].contains(&large.status), "{large:?}");
    let many = raw(at, &format!("GET / HTTP/1.1\r\nHost: {at}\r\n{}\r\n", "x: y\r\n".repeat(200)));
    assert!([0, 431].contains(&many.status), "{many:?}");
    assert!([0, 400].contains(&raw(at, "\u{16}\u{3}\u{1}nonsense\r\n\r\n").status));
    assert_eq!(get(at, "/", "").status, 200);
}

#[test]
fn a_large_file_has_the_time_it_needs() {
    // More than what the system keeps of it on the way.
    const LENGTH: usize = 32 << 20;
    let (folder, app, triggered) = (tempfile::tempdir().unwrap(), Arc::<FakeApp>::default(), Arc::default());
    files(folder.path(), "test");
    std::fs::write(folder.path().join("plugins/dev/test/web/film.mp4"), vec![7; LENGTH]).unwrap();
    let plugins = open(folder.path(), &app, &triggered, Times { request: Duration::from_millis(400), ..quick() });
    plugins.set_developer(true).unwrap();
    plugins.consent("test").unwrap();
    let bench = Bench { folder, app, plugins, triggered };
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let asked = |wait: Duration, each: Duration| {
        let stream = TcpStream::connect(at).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut stream = secure(stream);
        write!(stream, "GET /film.mp4 HTTP/1.1\r\nHost: {at}\r\nCookie: {cookie}\r\n\r\n").unwrap();
        std::thread::sleep(wait);
        let (mut all, mut piece, mut slept) = (0, vec![0; 1 << 16], 0);
        while let Ok(length @ 1..) = stream.read(&mut piece) {
            all += length;
            if all >> 20 > slept {
                slept = all >> 20;
                std::thread::sleep(each);
            }
        }
        all
    };
    // Slow, but moving: it takes more than four times of what a request has.
    assert!(asked(Duration::ZERO, Duration::from_millis(60)) > LENGTH);
    // Nobody takes it.
    assert!(asked(Duration::from_secs(2), Duration::ZERO) < LENGTH);
}

#[test]
fn connections_are_counted() {
    let bench = bench_with(quick(), &["one", "two", "three"]);
    let all: Vec<_> = ["one", "two", "three"].map(|id| bench.start_as(id, HERE, false, true)).into();
    let asked =
        |at, source| exchange(from(source, at).unwrap(), &format!("GET / HTTP/1.1\r\nHost: {at}\r\n\r\n")).status;
    let (near, other) = ([127, 0, 0, 1], [127, 0, 0, 3]);
    // One address takes what it can get: others still get in.
    let hold = |at, source, count| (0..count).map(|_| from(source, at).unwrap()).collect::<Vec<_>>();
    let held = hold(all[0], near, 12);
    until("no room for it", || asked(all[0], near) == 0);
    assert_eq!(asked(all[0], other), 200);
    drop(held);
    until("room again", || asked(all[0], near) == 200);
    // All servers together: 64. The last one has room for itself, and so has the
    // other address there.
    let mut held = Vec::new();
    for (i, source, count) in
        [(0, near, 12), (0, other, 12), (1, near, 12), (1, other, 12), (2, near, 12), (2, other, 3)]
    {
        held.extend(hold(all[i], source, count));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(asked(all[2], other), 200);
    held.extend(hold(all[2], other, 1));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(asked(all[2], other), 0);
    drop(held);
    until("room again", || asked(all[2], near) == 200);
}

#[test]
fn sockets_are_counted() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let held: Vec<_> = (0..4).map(|_| socket(at, &cookie).unwrap()).collect();
    until("four are in", || bench.item("test").clients == 4);
    assert!(socket(at, &cookie).unwrap_err().contains("429"));
    // Another device still gets in.
    let other = bench.paired("test", at);
    assert!(socket(at, &other).is_ok());
    drop(held);
    until("they left", || socket(at, &cookie).is_ok());
}

#[test]
fn too_much_closes_a_socket() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let fresh = || {
        let mut socket = socket(at, &cookie).unwrap();
        next(&mut socket);
        socket
    };
    let mut large = fresh();
    let _ = large.send(Message::text(format!("{{\"echo\":\"{}\"}}", "x".repeat(17_000))));
    assert!([4002, 0].contains(&closed(&mut large)));
    let mut flood = fresh();
    for _ in 0..200 {
        if flood.send(Message::text("{}")).is_err() {
            break;
        }
    }
    assert!([4002, 0].contains(&closed(&mut flood)));
    let mut odd = fresh();
    odd.send(Message::text("{nonsense")).unwrap();
    assert_eq!(closed(&mut odd), 4005);
    let mut odd = fresh();
    odd.send(Message::binary(vec![1, 2])).unwrap();
    assert_eq!(closed(&mut odd), 4005);
    // More than fits while it doesn't read.
    let mut slow = fresh();
    say(&mut slow, &json!({ "many": 400, "fill": 100_000 }));
    until("the slow one is out", || bench.item("test").clients == 0);
    // Of what only the newest counts, nothing piles up.
    let mut slow = fresh();
    say(&mut slow, &json!({ "many": 400, "fill": 100_000, "latest": "frame" }));
    std::thread::sleep(Duration::from_millis(500));
    let mut last = Json::Null;
    while last != json!(399) {
        last = next(&mut slow)["i"].clone();
    }
    say(&mut slow, &json!({ "echo": "still here" }));
    assert_eq!(next(&mut slow)["echo"], "still here");
}

#[test]
fn silence_closes_a_socket() {
    let times = Times { ping: Duration::from_millis(100), silent: Duration::from_millis(350), ..quick() };
    let bench = bench_with(times, &["test"]);
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let (mut silent, mut lively) = (socket(at, &cookie).unwrap(), socket(at, &cookie).unwrap());
    // Reading answers the pings.
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_secs(1) {
        assert!(!matches!(lively.read().unwrap(), Message::Close(_)));
    }
    until("only one is left", || bench.item("test").clients == 1);
    assert!([4004, 0].contains(&closed(&mut silent)));
}

#[test]
fn a_script_that_hangs_takes_the_server_with_it() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let mut phone = socket(at, &cookie).unwrap();
    next(&mut phone);
    say(&mut phone, &json!({ "hang": true }));
    until("it is off", || bench.item("test").on.is_none());
    assert!(matches!(bench.item("test").problem, Some(ServerProblem::Failed(_))));
    assert!(TcpStream::connect(at).is_err() && closed(&mut phone) == 0);
    // The user turns it on again, and the device is still known.
    bench
        .plugins
        .start_server("test", Choice { address: HERE, port: at.port(), with_app: false, telemetry: true })
        .unwrap();
    assert_eq!(bench.item("test").problem, None);
    assert!(socket(at, &cookie).is_ok());
}

#[test]
fn only_the_user_turns_it_on() {
    let bench = bench();
    let page = bench.plugins.page("test", Arc::new(|| {})).unwrap();
    shows(&page, "false 0 false  | client:invalid |");
    press(&page, "start", false);
    shows(&page, "| denied |");
    assert!(bench.app.asked().is_empty());
    // The user closes the dialog.
    press(&page, "start", true);
    until("asked", || bench.app.asked() == ["server of test"]);
    press(&page, "pair", true);
    shows(&page, "| unavailable |");
    let (plugins, at) = (bench.plugins.clone(), SocketAddr::new(HERE, port(HERE)));
    *bench.app.on_server.lock().unwrap() = Some(Box::new(move |id| {
        plugins.start_server(id, Choice { address: HERE, port: at.port(), with_app: false, telemetry: false }).unwrap();
    }));
    press(&page, "start", true);
    shows(&page, "true 0 false ");
    press(&page, "pair", true);
    until("shown", || bench.app.asked().last().unwrap() == "pairing for test");

    let cookie = bench.paired("test", at);
    let mut phone = socket(at, &cookie).unwrap();
    next(&mut phone);
    shows(&page, "true 1 false ");
    press(&page, "post", false);
    assert_eq!(next(&mut phone), json!({ "posted": "hello", "from": "page" }));
    press(&page, "send", false);
    assert_eq!(next(&mut phone), "from the page");
    // Nothing a phone says is a press.
    say(&mut phone, &json!({ "start": true }));
    assert_eq!(next(&mut phone), "denied");
    say(&mut phone, &json!({ "trigger": true }));
    assert_eq!(next(&mut phone)["kind"], "denied");
    assert!(!bench.triggered.load(Ordering::Relaxed));
    drop(phone);
    shows(&page, "| server:left |");

    press(&page, "stop", false);
    shows(&page, "false 0 false ");
    assert!(TcpStream::connect(at).is_err());
    *bench.app.on_server.lock().unwrap() = None;
}

#[test]
fn telemetry_waits_for_its_own_yes() {
    let bench = bench();
    let page = bench.plugins.page("test", Arc::new(|| {})).unwrap();
    shows(&page, "heard true");
    let at = bench.start_as("test", HERE, false, false);
    let cookie = bench.paired("test", at);
    let mut phone = socket(at, &cookie).unwrap();
    next(&mut phone);
    // Neither the page nor the server's script gets any.
    std::thread::sleep(Duration::from_millis(100));
    press(&page, "forget", false);
    shows(&page, "heard false");
    std::thread::sleep(Duration::from_millis(300));
    shows(&page, "heard false");
    say(&mut phone, &json!({ "heard": true }));
    assert_eq!(next(&mut phone), json!({ "heard": false }));
    // The user says yes, and takes it back.
    bench.plugins.set_server("test", false, true).unwrap();
    shows(&page, "true 1 true ");
    shows(&page, "heard true");
    std::thread::sleep(Duration::from_millis(100));
    say(&mut phone, &json!({ "heard": true }));
    assert_eq!(next(&mut phone), json!({ "heard": true }));
    bench.plugins.set_server("test", false, false).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    press(&page, "forget", false);
    shows(&page, "heard false");
    // Off, the plugin has what it had before.
    bench.plugins.stop_server("test");
    shows(&page, "heard true");
}

#[test]
fn it_is_off_after_a_start_unless_the_user_said_otherwise() {
    let bench = bench_with(quick(), &["one", "two"]);
    let (one, two) = (bench.start_as("one", HERE, false, true), bench.start_as("two", HERE, true, false));
    let cookie = bench.paired("two", two);
    drop(bench.plugins);
    // Everything ends with the app.
    until("both are gone", || TcpStream::connect(one).is_err() && TcpStream::connect(two).is_err());
    let plugins = open(bench.folder.path(), &bench.app, &bench.triggered, quick());
    plugins.run_workers();
    until("two is back", || TcpStream::connect(two).is_ok());
    assert!(TcpStream::connect(one).is_err());
    assert_eq!(get(two, "/", &cookie).body, "<h1>two</h1>");
    let items = plugins.list();
    let saved = |id: &str| items.iter().find(|item| item.id == id).unwrap().server.clone().unwrap().saved;
    assert!(saved("one").telemetry && !saved("one").with_app && saved("two").with_app && !saved("two").telemetry);
    // Turned off as a plugin, it is no server either.
    plugins.set_enabled("two", false).unwrap();
    assert!(TcpStream::connect(two).is_err());
}

#[test]
fn a_taken_port_or_a_lost_address_is_said() {
    let bench = bench();
    let taken = TcpListener::bind((HERE, 0)).unwrap();
    let port = taken.local_addr().unwrap().port();
    let choice = Choice { address: HERE, port, with_app: false, telemetry: false };
    assert_eq!(bench.plugins.start_server("test", choice), Err(ServerProblem::PortTaken(port)));
    assert!(bench.item("test").on.is_none());
    assert_eq!(bench.item("test").problem, Some(ServerProblem::PortTaken(port)));
    let page = bench.plugins.page("test", Arc::new(|| {})).unwrap();
    shows(&page, "false 0 false port-taken");
    // It stays the plugin's: nothing moves by itself.
    assert_eq!(bench.plugins.suggested_port("test", HERE), port);
    for address in ["10.99.98.97", "8.8.8.8", "0.0.0.0", "127.0.0.2"] {
        let choice = Choice { address: address.parse().unwrap(), ..choice };
        assert_eq!(bench.plugins.start_server("test", choice), Err(ServerProblem::AddressGone), "{address}");
    }
    assert!(matches!(bench.plugins.start_server("test", Choice { port: 80, ..choice }), Err(ServerProblem::Failed(_))));
    drop(taken);
    bench.plugins.start_server("test", choice).unwrap();
    assert_eq!(bench.item("test").problem, None);
}

#[test]
fn there_is_an_end_to_servers() {
    let ids = ["one", "two", "three", "four", "five"];
    let bench = bench_with(quick(), &ids);
    for id in &ids[..4] {
        bench.start_as(id, HERE, false, false);
    }
    let choice = Choice { address: HERE, port: port(HERE), with_app: false, telemetry: false };
    assert_eq!(bench.plugins.start_server("five", choice), Err(ServerProblem::TooMany));
    bench.plugins.stop_server("one");
    bench.plugins.start_server("five", choice).unwrap();
    // A new port is no other plugin's, whether that one is on or not.
    let first = bench.plugins.suggested_port("none", HERE);
    assert!((47_800..47_900).contains(&first));
}

#[test]
fn what_the_user_decided_goes_with_the_plugin() {
    let bench = bench();
    let at = bench.start_as("test", HERE, true, true);
    bench.paired("test", at);
    std::fs::remove_dir_all(bench.folder.path().join("plugins/dev/test")).unwrap();
    bench.plugins.refresh_dev().unwrap();
    assert!(TcpStream::connect(at).is_err());
    bench.plugins.remove("test").unwrap();
    let saved = std::fs::read_to_string(bench.folder.path().join("plugins/plugins.json")).unwrap();
    assert!(!saved.contains("devices"), "{saved}");
}

#[test]
fn the_page_loads_again_in_another_language() {
    let bench = bench();
    let at = bench.start();
    let cookie = bench.paired("test", at);
    let mut phone = socket(at, &cookie).unwrap();
    next(&mut phone);
    *bench.app.locale.lock().unwrap() = "zh_CN".into();
    bench.plugins.language_changed();
    assert_eq!(closed(&mut phone), 4001);
}

#[test]
fn a_manifest_says_both_or_neither() {
    for (server, capability) in [(true, false), (false, true)] {
        let (folder, app) = (tempfile::tempdir().unwrap(), Arc::<FakeApp>::default());
        files(folder.path(), "test");
        let file = folder.path().join("plugins/dev/test/manifest.json");
        let mut manifest: Json = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        if !server {
            manifest.as_object_mut().unwrap().remove("server");
        }
        if !capability {
            manifest["capabilities"] = json!([]);
        }
        std::fs::write(&file, manifest.to_string()).unwrap();
        let plugins = open(folder.path(), &app, &Arc::default(), quick());
        plugins.set_developer(true).unwrap();
        assert!(plugins.list()[0].package.is_none());
    }
}

#[test]
fn a_phone_triggers_one_action_for_each_message_if_the_user_lets_it() {
    let bench = bench();
    let page = bench.plugins.page("test", Arc::new(|| {})).unwrap();
    // First of all: a press counts for some seconds, also for what comes after it.
    shows(&page, "acts ");
    press(&page, "allow", false);
    shows(&page, "| denied |");
    assert!(bench.app.asked().iter().all(|ask| !ask.contains("phone actions")));
    press(&page, "forget", false);
    shows(&page, "|  | acts");

    let at = bench.start();
    let (one, other) = (bench.paired("test", at), bench.paired("test", at));
    let (mut phone, mut second) = (socket(at, &one).unwrap(), socket(at, &other).unwrap());
    let number = |hello: Json| hello["hello"].as_u64().unwrap();
    let (first, other) = (number(next(&mut phone)), number(next(&mut second)));
    let kind = |answer: Json| answer["kind"].as_str().unwrap_or("none").to_string();

    // Off until the user says so, also for who sits at the computer.
    say(&mut phone, &json!({ "trigger": true }));
    assert_eq!(kind(next(&mut phone)), "denied");
    press(&page, "trigger", true);
    shows(&page, "| denied |");
    press(&page, "allow", true);
    until("the app asks", || bench.app.asked().iter().any(|ask| ask == "phone actions of test"));
    assert!(!bench.triggered.load(Ordering::Relaxed));

    bench.plugins.allow_actions("test", true).unwrap();
    shows(&page, "acts true");
    say(&mut phone, &json!({ "trigger": true }));
    let pressed = next(&mut phone)["press"].as_u64().unwrap();
    say(&mut phone, &json!({ "trigger": true }));
    assert_ne!(next(&mut phone)["press"].as_u64().unwrap(), pressed);
    assert!(bench.triggered.load(Ordering::Relaxed));

    // The message that asks for it is used up by the other's name only once:
    // who said nothing pressed nothing, and who is gone neither.
    say(&mut phone, &json!({ "trigger": true, "as": other }));
    assert_eq!(kind(next(&mut phone)), "denied");
    drop(second);
    until("it is gone", || bench.item("test").clients == 1);
    say(&mut phone, &json!({ "trigger": true, "as": other }));
    assert_eq!(kind(next(&mut phone)), "denied");
    assert_ne!(first, other);

    press(&page, "forbid", false);
    shows(&page, "acts false");
    say(&mut phone, &json!({ "trigger": true }));
    assert_eq!(kind(next(&mut phone)), "denied");
    // The answer stays with the plugin.
    bench.plugins.allow_actions("test", true).unwrap();
    assert!(bench.item("test").saved.actions && bench.item("test").acts);
    // Turned off for everybody, it has to ask again.
    bench.plugins.allow_no_actions().unwrap();
    shows(&page, "acts false");
    assert!(!bench.item("test").saved.actions);
}

/// A script that answers late presses nothing any more.
#[test]
fn a_message_of_long_ago_is_no_press() {
    let bench = bench();
    let at = bench.start();
    bench.plugins.allow_actions("test", true).unwrap();
    let cookie = bench.paired("test", at);
    let mut phone = socket(at, &cookie).unwrap();
    next(&mut phone);
    say(&mut phone, &json!({ "late": 2300 }));
    assert_eq!(next(&mut phone)["kind"], "denied");
}

/// What lay in the network, or in a phone that slept, and comes all at once.
#[test]
fn a_press_that_was_long_under_way_is_none() {
    let times = Times { ping: Duration::from_millis(300), ..quick() };
    let bench = bench_with(times, &["test"]);
    let at = bench.start();
    bench.plugins.allow_actions("test", true).unwrap();
    let cookie = bench.paired("test", at);
    let mut phone = socket(at, &cookie).unwrap();
    let (begun, page) = pulse(&mut phone);
    assert_eq!(page, "1.0.0 en");
    std::thread::sleep(Duration::from_millis(2_300));
    for (sent, counts) in [(Some(begun), false), (None, false), (Some(begun + 2_300), true), (Some(u64::MAX), true)] {
        let time = sent.map(|sent| format!("{sent} ")).unwrap_or_default();
        phone.send(Message::text(format!("{time}{}", json!({ "trigger": true })))).unwrap();
        let answer = loop {
            let answer = next(&mut phone);
            if answer.get("hello").is_none() {
                break answer;
            }
        };
        assert_eq!(answer["press"].is_u64(), counts, "{sent:?}: {answer}");
    }
}
