//! What a plugin can't do, each tried by a script that tries.

#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::module::Content;
use sctoolbox_plugins::modules::Modules;
use sctoolbox_plugins::native::{AppEvents, modules};
use sctoolbox_plugins::pictures::Raster;
#[cfg(unix)]
use sctoolbox_plugins::places::Elevate;
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::session::{Bounds, Kind};
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, PLAIN, Page};
use sctoolbox_plugins::{
    Caller, Capability, ErrorKind, EventSource, HostError, InputEvent, Module, Op, Risk, Sink, State, Stop, Text,
};
use serde_json::{Value as Json, json};
use std::any::Any;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Bench {
    modules: Modules,
    app: Arc<FakeApp>,
    web: Arc<FakeWeb>,
    folder: tempfile::TempDir,
}

/// `secret.txt` lies beside the game's folder, not in it.
fn bench() -> Bench {
    let folder = tempfile::tempdir().unwrap();
    let game = folder.path().join("LIVE");
    std::fs::create_dir_all(game.join("logs")).unwrap();
    std::fs::write(game.join("Game.log"), "log").unwrap();
    std::fs::write(game.join("user.cfg"), "private").unwrap();
    std::fs::write(game.join("logs/a.log"), "a").unwrap();
    std::fs::write(folder.path().join("secret.txt"), "secret").unwrap();
    let app = Arc::new(FakeApp { game: Some(game), ..FakeApp::default() });
    let web = Arc::new(FakeWeb::default());
    let modules = modules(
        &(app.clone() as _),
        &folder.path().join("data"),
        web.clone(),
        Arc::new(NoElevation),
        &AppEvents::default(),
    );
    Bench { modules, app, web, folder }
}

fn manifest(capabilities: &Json) -> Json {
    json!({
        "id": "test", "name": { "en": "Test" }, "description": { "en": "Test" }, "version": "1.0.0",
        "api": "1.0", "icon": "puzzle", "author": "test", "main": "main.js", "capabilities": capabilities,
    })
}

/// A page that runs `body`, an async function's, on start and shows how it
/// ended.
fn run(bench: &Bench, capabilities: &Json, body: &str) -> String {
    let script = format!(
        "(() => {{ {PLAIN} let shown = 'waiting'; return plain({{
            async start() {{ try {{ shown = 'done ' + JSON.stringify(await (async () => {{ {body} }})()) }}
                catch (error) {{ shown = 'refused ' + error.kind + ' ' + error.message }} }},
            view: () => ({{ t: 'text', p: {{ value: shown }}, c: [] }}) }}) }})()"
    );
    let page = Page::script(&script, manifest(capabilities), &bench.modules).unwrap();
    let node = page.wait(|node| node.text("value") != "waiting").unwrap();
    node.text("value").to_string()
}

/// A script that ends with `return plain({ .. })`.
fn plain(body: &str) -> String {
    format!("(() => {{ {PLAIN} {body} }})()")
}

fn call(op: &str, args: &Json) -> String {
    format!("return await sct.call('{op}', {args})")
}

#[test]
fn what_is_not_declared_is_denied() {
    let bench = bench();
    for (op, args) in [
        ("files.readText", json!({ "scope": "game", "path": "Game.log" })),
        ("net.fetch", json!({ "url": "https://example.org/" })),
        ("system.info", json!(null)),
        ("system.processes", json!(null)),
        ("registry.read", json!({ "key": "HKCU\\Software\\x", "value": "y" })),
        ("elevate.run", json!({ "operation": "x" })),
        ("clipboard.write", json!({ "text": "x" })),
        ("notify.show", json!({ "title": "x", "body": "" })),
        ("game.install", json!(null)),
    ] {
        let result = run(&bench, &json!([]), &call(op, &args));
        assert!(result.starts_with("refused denied"), "{op}: {result}");
    }
    assert!(run(&bench, &json!([]), &call("files.nothing", &json!({}))).starts_with("refused"));
    assert!(bench.app.asked().is_empty());
}

#[test]
fn the_sandbox_has_nothing_of_the_system() {
    let result = run(
        &bench(),
        &json!([]),
        "const names = ['process', 'require', 'Deno', 'XMLHttpRequest', 'WebSocket', 'window', 'document'];
         return names.filter((name) => { try { return (0, eval)('typeof ' + name) !== 'undefined' } catch { return false } })",
    );
    // No `eval` at all is as good.
    assert!(result == "done []" || result.starts_with("refused"), "{result}");
}

#[test]
fn files_outside_the_declared_paths_are_denied() {
    let bench = bench();
    let rights = json!([{ "name": "files.read", "scope": "game", "paths": ["Game.log", "logs/**"] }]);
    let read = |path: &str| run(&bench, &rights, &call("files.readText", &json!({ "scope": "game", "path": path })));
    assert_eq!(read("Game.log"), "done \"log\"");
    assert_eq!(read("logs/a.log"), "done \"a\"");
    let secret = bench.folder.path().join("secret.txt");
    for path in [
        "user.cfg",
        "../secret.txt",
        "logs/../user.cfg",
        "logs/../../secret.txt",
        "logs/./a.log",
        secret.to_str().unwrap(),
        "C:/Windows/win.ini",
        "C:\\Windows\\win.ini",
        "\\\\server\\share\\x",
        "logs\\..\\user.cfg",
        "logs/a.log:stream",
        "logs/NUL",
        "logs/a\0.log",
    ] {
        let result = read(path);
        assert!(result.starts_with("refused denied"), "{path:?}: {result}");
    }
    // Reading is not writing, and another scope is another permission.
    for (op, args) in [
        ("files.writeText", json!({ "scope": "game", "path": "Game.log", "text": "x" })),
        ("files.remove", json!({ "scope": "game", "path": "Game.log" })),
        ("files.readText", json!({ "scope": "own", "path": "Game.log" })),
    ] {
        assert!(run(&bench, &rights, &call(op, &args)).starts_with("refused denied"), "{op}");
    }
}

#[test]
fn every_installation_can_be_read_by_its_number() {
    let bench = bench();
    let rights = json!([{ "name": "files.read", "scope": "games", "paths": ["Game.log", "logs", "logs/*"] }]);
    let read = |path: &str| run(&bench, &rights, &call("files.readText", &json!({ "scope": "games", "path": path })));
    assert_eq!(read("0/Game.log"), "done \"log\"");
    assert!(read("1/Game.log").starts_with("refused missing"));
    for path in ["Game.log", "-1/Game.log", "0/user.cfg", "0/../secret.txt", "0/logs/../user.cfg"] {
        let result = read(path);
        assert!(result.starts_with("refused denied") || result.starts_with("refused invalid"), "{path:?}: {result}");
    }
    let list = run(&bench, &rights, &call("files.list", &json!({ "scope": "games", "path": "0/logs" })));
    assert!(list.contains(r#""path":"0/logs/a.log""#), "{list}");
    let write = json!([{ "name": "files.write", "scope": "games", "paths": ["Game.log"] }]);
    assert!(Page::script("() => null", manifest(&write), &bench.modules).is_err());
}

#[cfg(unix)]
#[test]
fn links_lead_nowhere_else() {
    use std::os::unix::fs::symlink;
    let bench = bench();
    let (root, game) = (bench.folder.path(), bench.folder.path().join("LIVE"));
    symlink(root.join("secret.txt"), game.join("logs/out.log")).unwrap();
    symlink("../../secret.txt", game.join("logs/up.log")).unwrap();
    symlink("../user.cfg", game.join("logs/beside.log")).unwrap();
    symlink(root, game.join("logs/folder")).unwrap();
    symlink("a.log", game.join("logs/fine.log")).unwrap();
    let rights = json!([
        { "name": "files.read", "scope": "game", "paths": ["logs/**"] },
        { "name": "files.write", "scope": "game", "paths": ["logs/**"] },
        { "name": "files.delete", "scope": "game", "paths": ["logs/**"] },
    ]);
    let read = |path: &str| run(&bench, &rights, &call("files.readText", &json!({ "scope": "game", "path": path })));
    assert_eq!(read("logs/fine.log"), "done \"a\"");
    for path in ["logs/out.log", "logs/up.log", "logs/beside.log", "logs/folder/secret.txt"] {
        let result = read(path);
        assert!(result.starts_with("refused"), "{path}: {result}");
    }
    let write = json!({ "scope": "game", "path": "logs/folder/new.txt", "text": "x" });
    assert!(run(&bench, &rights, &call("files.writeText", &write)).starts_with("refused"));
    assert!(!root.join("new.txt").exists());
    // Removing a folder takes the links in it, not what they lead to.
    let removed = run(&bench, &rights, &call("files.remove", &json!({ "scope": "game", "path": "logs" })));
    assert_eq!(removed, "done null");
    assert!(!game.join("logs").exists());
    assert_eq!(std::fs::read_to_string(root.join("secret.txt")).unwrap(), "secret");
    assert_eq!(std::fs::read_to_string(game.join("user.cfg")).unwrap(), "private");
}

/// `<image source>` has the rules of `files.read`.
#[test]
fn pictures_are_opened_like_files_are_read() {
    let bench = bench();
    let game = bench.folder.path().join("LIVE");
    #[cfg(unix)]
    for (to, link) in [("../../secret.txt", "logs/up.png"), ("../user.cfg", "logs/beside.png")] {
        std::os::unix::fs::symlink(to, game.join(link)).unwrap();
    }
    std::fs::create_dir(game.join("logs/folder")).unwrap();
    let open = |rights: Json, source: Json| {
        let script = plain("return plain({ view: () => ({ t: 'text', p: { value: 'x' }, c: [] }) })");
        let page = Page::script(&script, manifest(&rights), &bench.modules).unwrap();
        page.session.open_file(&source).map(|file| std::io::read_to_string(file).unwrap()).map_err(|error| error.kind)
    };
    let rights = json!([{ "name": "files.read", "scope": "game", "paths": ["logs", "logs/**"] }]);
    let of = |path: &str| open(rights.clone(), json!({ "scope": "game", "path": path }));
    assert_eq!(of("logs/a.log"), Ok("a".into()));
    assert_eq!(of("logs/none.png"), Err(ErrorKind::Missing));
    assert_eq!(of("logs/folder"), Err(ErrorKind::Invalid));
    for path in ["user.cfg", "../secret.txt", "logs/../user.cfg", "/etc/hostname"] {
        assert_eq!(of(path), Err(ErrorKind::Denied), "{path}");
    }
    #[cfg(unix)]
    for path in ["logs/up.png", "logs/beside.png"] {
        assert!(of(path).is_err(), "{path}");
    }
    let source = json!({ "scope": "game", "path": "logs/a.log" });
    for rights in [
        json!([]),
        json!([{ "name": "files.write", "scope": "game", "paths": ["logs/**"] }]),
        json!([{ "name": "files.read", "scope": "launcher", "paths": ["logs/**"] }]),
    ] {
        assert_eq!(open(rights.clone(), source.clone()), Err(ErrorKind::Denied), "{rights}");
    }
    // What was never picked.
    let picked = json!({ "scope": "picked", "path": "1" });
    assert!(open(json!([{ "name": "files.pick" }]), picked).is_err());
}

#[test]
fn removing_stops_at_what_is_declared() {
    let bench = bench();
    let rights = json!([{ "name": "files.delete", "scope": "game", "paths": ["**"] }]);
    let remove = |path: &str| run(&bench, &rights, &call("files.remove", &json!({ "scope": "game", "path": path })));
    assert!(remove("").starts_with("refused denied"));
    assert!(bench.folder.path().join("LIVE/Game.log").exists());
    // `*` is one name and not what is below it.
    let narrow = json!([{ "name": "files.delete", "scope": "game", "paths": ["logs/*"] }]);
    let result = run(&bench, &narrow, &call("files.remove", &json!({ "scope": "game", "path": "logs" })));
    assert!(result.starts_with("refused denied"), "{result}");
}

#[test]
fn programs_are_never_written() {
    let bench = bench();
    let rights = json!([{ "name": "files.write", "scope": "game", "paths": ["**"] }]);
    for name in ["Bin64/x.exe", "x.DLL", "start.bat", "x.ps1"] {
        let args = json!({ "scope": "game", "path": name, "text": "x" });
        assert!(run(&bench, &rights, &call("files.writeText", &args)).starts_with("refused denied"), "{name}");
    }
    let fine = json!({ "scope": "game", "path": "data/new/user.cfg", "text": "x" });
    assert_eq!(run(&bench, &rights, &call("files.writeText", &fine)), "done null");
    assert_eq!(std::fs::read_to_string(bench.folder.path().join("LIVE/data/new/user.cfg")).unwrap(), "x");
}

#[test]
fn the_network_ends_at_the_declared_hosts() {
    let bench = bench();
    bench.web.put("https://api.example.org/a", "fine");
    bench.web.put("https://evil.example.com/", "stolen");
    bench.web.redirect("https://api.example.org/away", "https://evil.example.com/");
    let rights = json!([{ "name": "net.fetch", "hosts": ["api.example.org", "*.cdn.example.net"] }]);
    let fetch = |url: &str| run(&bench, &rights, &call("net.fetch", &json!({ "url": url })));
    assert!(fetch("https://api.example.org/a").contains("fine"));
    assert!(fetch("https://x.cdn.example.net/").contains("404"));
    for url in [
        "http://api.example.org/a",
        "https://api.example.org/away",
        "https://evil.example.com/",
        "https://api.example.org.evil.example.com/",
        "https://api.example.org@evil.example.com/",
        "https://api.example.org:8443/",
        "https://cdn.example.net/",
        "https://127.0.0.1/",
        "https://[::1]/",
        "file:///etc/passwd",
    ] {
        let result = fetch(url);
        assert!(result.starts_with("refused denied"), "{url}: {result}");
    }
}

#[test]
fn hosts_and_paths_of_a_manifest_are_checked() {
    let bench = bench();
    for right in [
        json!({ "name": "shell.run" }),
        json!({ "name": "net.fetch", "hosts": ["*"] }),
        json!({ "name": "net.fetch", "hosts": ["*.com"] }),
        json!({ "name": "net.fetch", "hosts": ["127.0.0.1"] }),
        json!({ "name": "net.fetch", "hosts": [] }),
        json!({ "name": "net.fetch" }),
        json!({ "name": "files.read", "scope": "home", "paths": ["**"] }),
        json!({ "name": "files.read", "scope": "game", "paths": ["../**"] }),
        json!({ "name": "files.read", "scope": "game", "paths": ["/etc/*"] }),
        json!({ "name": "files.read", "scope": "game", "paths": ["a"], "extra": true }),
        json!({ "name": "elevate.run", "operations": ["format-disk"] }),
        json!({ "name": "registry.read", "keys": ["HKLM"] }),
    ] {
        let script = "() => null";
        assert!(Page::script(script, manifest(&json!([right])), &bench.modules).is_err(), "{right}");
    }
}

#[test]
fn some_things_need_a_press() {
    let bench = bench();
    let rights = json!([{ "name": "clipboard.write" }, { "name": "links.open", "hosts": ["example.org"] }]);
    assert!(run(&bench, &rights, &call("clipboard.write", &json!({ "text": "x" }))).starts_with("refused denied"));
    let script = "() => ({ t: 'button', p: { label: 'go', onPress: async () => {
        await sct.call('clipboard.write', { text: 'x' }); await sct.call('links.open', { url: 'https://example.org/' }) } }, c: [] })";
    let page = Page::script(script, manifest(&rights), &bench.modules).unwrap();
    page.wait(|_| true).unwrap();
    page.press("go").unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while bench.app.asked().len() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(bench.app.asked(), ["copy x", "open https://example.org/"]);
}

#[test]
fn links_of_a_list_go_anywhere_but_only_by_https() {
    let bench = bench();
    let rights = json!([{ "name": "links.open", "hosts": ["*"] }]);
    let script = &plain("const shown = []; const go = async () => {
        for (const url of ['https://example.org/a', 'http://example.org/', 'file:///etc/passwd', 'https://a:b@example.org/'])
            try { await sct.call('links.open', { url }); shown.push('done') } catch (error) { shown.push(error.kind) } };
        return plain({ view: () => ({ t: 'button', p: { label: shown.join(' '), key: 'go', onPress: go }, c: [] }) })");
    let page = Page::script(script, manifest(&rights), &bench.modules).unwrap();
    page.wait(|_| true).unwrap();
    page.press("go").unwrap();
    page.wait(|node| node.text("label") == "done denied denied denied").unwrap();
    assert_eq!(bench.app.asked(), ["open https://example.org/a"]);
    // Only for links, and not beside others.
    for (name, hosts) in [("net.fetch", json!(["*"])), ("links.open", json!(["*", "example.org"]))] {
        let rights = json!([{ "name": name, "hosts": hosts }]);
        assert!(Page::script(script, manifest(&rights), &bench.modules).is_err());
    }
}

/// Notes what it is asked for, and answers with a yes or a no.
#[cfg(unix)]
struct Prompt {
    yes: bool,
    asked: Mutex<Vec<String>>,
}

#[cfg(unix)]
impl Elevate for Prompt {
    fn operations(&self) -> Vec<(&'static str, Text)> {
        Vec::new()
    }

    fn run(&self, _operation: &str, _args: &Json) -> Result<Json, HostError> {
        unreachable!("not declared")
    }

    fn change_game_files(
        &self,
        game: &Path,
        changes: &[(&str, Option<&str>)],
        refused: std::io::ErrorKind,
    ) -> Option<Result<(), HostError>> {
        assert_eq!(refused, std::io::ErrorKind::PermissionDenied);
        assert!(game.ends_with("LIVE"));
        self.asked.lock().unwrap().extend(changes.iter().map(|(path, text)| format!("{path}={text:?}")));
        Some(if self.yes { Ok(()) } else { Err(HostError::new(ErrorKind::Cancelled, "no")) })
    }

    fn open_game_folder(&self, game: &Path) -> Option<Result<(), HostError>> {
        self.asked.lock().unwrap().push("open".into());
        if !self.yes {
            return Some(Err(HostError::new(ErrorKind::Cancelled, "no")));
        }
        std::fs::set_permissions(game, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        Some(Ok(()))
    }
}

#[cfg(unix)]
#[test]
fn what_the_game_folder_refuses_is_asked_for_once() {
    use std::os::unix::fs::PermissionsExt;
    let bench = bench();
    let game = bench.folder.path().join("LIVE");
    std::fs::set_permissions(&game, PermissionsExt::from_mode(0o555)).unwrap();
    if std::fs::write(game.join("probe"), "").is_ok() {
        return; // Root may write anyway.
    }
    let rights = json!([
        { "name": "files.write", "scope": "game", "paths": ["user.cfg"] },
        { "name": "files.delete", "scope": "game", "paths": ["Game.log"] },
    ]);
    let script = &plain("const shown = []; const go = async () => { for (const [op, args] of [
            ['files.writeText', { scope: 'game', path: 'user.cfg', text: 'new' }],
            ['files.remove', { scope: 'game', path: 'Game.log' }],
        ]) { try { await sct.call(op, args); shown.push('done') } catch (error) { shown.push(error.kind) } } };
        return plain({ start: go, view: () => ({ t: 'button', p: { label: shown.join(' '), key: 'go', onPress: go }, c: [] }) })");
    for (yes, first, second) in [(true, "done done", "done done"), (false, "cancelled denied", "cancelled denied")] {
        let prompt = Arc::new(Prompt { yes, asked: Mutex::default() });
        let data = bench.folder.path().join("data");
        let (app, web) = (bench.app.clone() as _, bench.web.clone());
        let modules = modules(&app, &data, web, prompt.clone(), &AppEvents::default());
        let page = Page::script(script, manifest(&rights), &modules).unwrap();
        // On its own it may not even ask.
        page.wait(|node| node.text("label") == "denied denied").unwrap();
        assert!(prompt.asked.lock().unwrap().is_empty());
        page.press("go").unwrap();
        page.wait(|node| node.text("label") == format!("denied denied {first}")).unwrap();
        let all = ["user.cfg=Some(\"new\")", "Game.log=None"];
        let asked = if yes { &all[..] } else { &all[..1] };
        assert_eq!(*prompt.asked.lock().unwrap(), asked);
        // Another press is another question.
        std::thread::sleep(Duration::from_millis(5));
        page.press("go").unwrap();
        page.wait(|node| node.text("label") == format!("denied denied {first} {second}")).unwrap();
        assert_eq!(prompt.asked.lock().unwrap().len(), 2 * asked.len());
    }
    std::fs::set_permissions(&game, PermissionsExt::from_mode(0o755)).unwrap();
}

const UNSEEN: Duration = Duration::from_millis(1_500);

fn script(script: &str, kind: Kind) -> Page {
    let bounds = Bounds { unseen: UNSEEN, span: 1.5 };
    Page::script_within(script, manifest(&json!([])), &bench().modules, kind, bounds).unwrap()
}

/// Looks at it as the app does.
fn ends(page: &Page) -> Stop {
    let began = Instant::now();
    loop {
        match page.session.state() {
            State::Stopped(stop) => return stop,
            _ if began.elapsed() > Duration::from_secs(30) => panic!("still running"),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

const ENDLESS: [&str; 4] = [
    "(() => { while (true) {} })()",
    "() => { while (true) {} }",
    "() => { sct.ui.useEffect(() => { for (;;) {} }, []) }",
    // Promises that go on for ever without the app.
    "() => { sct.ui.useEffect(() => { (async () => { for (;;) await null })() }, []) }",
];

/// How many threads of scripts there are in this process.
#[cfg(target_os = "linux")]
fn threads(name: &str) -> usize {
    let all = std::fs::read_dir("/proc/self/task").unwrap().flatten();
    let named = all.filter(|task| std::fs::read_to_string(task.path().join("comm")).is_ok_and(|is| is.trim() == name));
    named.count()
}

#[test]
fn a_page_computes_for_as_long_as_it_is_in_front() {
    for endless in ENDLESS {
        let page = script(endless, Kind::Page);
        std::thread::sleep(UNSEEN + Duration::from_millis(700));
        assert!(page.session.is_computing() && page.session.is_busy(), "{endless}");
        assert!(matches!(page.session.state(), State::Starting | State::Running), "{endless}");
        // Left behind, it has so much longer.
        page.session.front(false);
        let left = Instant::now();
        assert_eq!(ends(&page), Stop::TooLong, "{endless}");
        assert!(left.elapsed() >= UNSEEN, "{endless}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn a_closed_page_ends_at_once_whatever_it_does() {
    let manifest = json!({
        "id": "endless", "name": { "en": "Test" }, "description": { "en": "Test" }, "version": "1.0.0", "api": "1.0",
        "author": "Test", "icon": "fa_file_zipper", "main": "main.js",
    });
    let modules = bench().modules;
    for endless in ENDLESS {
        let page = Page::script(endless, manifest.clone(), &modules).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(threads("plugin-endless"), 1);
        page.session.close();
        let closed = Instant::now();
        while threads("plugin-endless") > 0 {
            assert!(closed.elapsed() < Duration::from_secs(2), "its thread goes on: {endless}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn what_lasts_has_little_time_for_each_turn() {
    for endless in ENDLESS {
        let began = Instant::now();
        assert_eq!(ends(&script(endless, Kind::Overlay)), Stop::TooLong, "{endless}");
        assert!(began.elapsed() < Duration::from_secs(12), "{endless}");
    }
    let steps = "() => { sct.ui.useEffect(() => { (async () => {
        for (;;) { const end = Date.now() + 300; while (Date.now() < end) {} await sct.call('app.sleep', { ms: 1 }) } })() }, []) }";
    // What the thread computed counts, not the time that went by.
    assert_eq!(ends(&script(steps, Kind::Overlay)), Stop::TooLong);
}

#[test]
fn a_workers_run_has_an_end() {
    let steps = "async () => { for (;;) { const end = Date.now() + 50; while (Date.now() < end) {} await sct.call('app.sleep', { ms: 1 }) } }";
    for endless in ["() => { for (;;) {} }", steps, "() => sct.call('app.sleep', { ms: 3600000 })"] {
        let began = Instant::now();
        assert_eq!(ends(&script(endless, Kind::Worker(json!({ "type": "start" })))), Stop::TooLong, "{endless}");
        assert!(began.elapsed() >= UNSEEN && began.elapsed() < UNSEEN * 12, "{endless}");
    }
}

#[test]
fn a_page_left_for_long_rests_until_the_user_is_back() {
    let clock = "() => { const [n, set] = sct.ui.useState(0);
        sct.ui.useEffect(() => { (async () => { for (;;) { await sct.call('app.sleep', { ms: 200 }); set((n) => n + 1) } })() }, []);
        return String(n) }";
    let page = script(clock, Kind::Page);
    let shown = || page.session.page().map(|page| page.outline());
    page.session.front(false);
    std::thread::sleep(UNSEEN + Duration::from_millis(400));
    let then = shown();
    assert!(then.is_some());
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(shown(), then, "it goes on");
    assert_eq!(page.session.state(), State::Running);
    page.session.front(true);
    std::thread::sleep(Duration::from_millis(700));
    assert_ne!(shown(), then);
}

#[test]
fn memory_has_a_limit() {
    let stop =
        ends(&script("() => { const all = []; for (;;) all.push('x'.repeat(100000) + all.length) }", Kind::Page));
    assert_eq!(stop, Stop::TooMuchMemory);
    let stop = ends(&script("() => { const all = []; for (;;) all.push({}) }", Kind::Page));
    assert_eq!(stop, Stop::TooMuchMemory);
}

#[test]
fn errors_show_and_dont_stop_the_page() {
    let bench = bench();
    let script = "() => { const [bad, set] = sct.ui.useState(true); sct.ui.useEffect(() => sct.listen('message', () => set(false)), []);
        if (bad) throw new Error('oops'); return { t: 'text', p: { value: 'well' }, c: [] } }";
    let page = Page::script(script, manifest(&json!([])), &bench.modules).unwrap();
    page.wait_text("oops").unwrap();
    page.session.message(&json!(null), "x");
    page.wait_text("well").unwrap();
}

#[test]
fn a_page_too_large_is_refused() {
    let bench = bench();
    let script = "() => ({ t: 'view', p: {}, c: Array.from({ length: 12000 }, () => ({ t: 'text', p: {}, c: [] })) })";
    let page = Page::script(script, manifest(&json!([])), &bench.modules).unwrap();
    page.wait_text("more than 10000 components").unwrap();
}

#[test]
fn closing_ends_a_busy_plugin() {
    let bench = bench();
    let script = "() => { sct.ui.useEffect(() => { (async () => { for (;;) await sct.call('app.sleep', { ms: 1 }) })() }, []); return 'busy' }";
    let page = Page::script(script, manifest(&json!([])), &bench.modules).unwrap();
    page.wait(|_| true).unwrap();
    page.session.close();
    assert_eq!(page.session.state(), State::Stopped(Stop::Closed));
}

/// Known: a regular expression's backtracking can't be interrupted. The page
/// is given up, and nobody waits for it.
#[test]
fn a_regular_expression_can_hang_only_its_own_thread() {
    let bench = bench();
    let script = "() => String(/^(a+)+$/.test('a'.repeat(28) + 'b'))";
    let began = Instant::now();
    let page = Page::script(script, manifest(&json!([])), &bench.modules).unwrap();
    page.session.close();
    assert_eq!(page.session.state(), State::Stopped(Stop::Closed));
    assert!(began.elapsed() < Duration::from_secs(1), "the caller waited");
}

#[test]
fn stores_are_each_plugins_own() {
    let bench = bench();
    assert_eq!(
        run(
            &bench,
            &json!([]),
            "await sct.call('storage.set', { key: 'a', value: [1] }); return await sct.call('storage.get', { key: 'a' })"
        ),
        "done [1]"
    );
    assert!(Path::new(&bench.folder.path().join("data/test/storage.json")).exists());
    let full = "await sct.call('storage.set', { key: 'a', value: 'x'.repeat(2000000) })";
    assert!(run(&bench, &json!([]), full).starts_with("refused limit"));
    assert_eq!(run(&bench, &json!([]), &call("storage.get", &json!({ "key": "a" }))), "done [1]");
}

/// Counts who listens, and keeps the way in for the test.
#[derive(Clone, Default)]
struct Sticks {
    sinks: Arc<Mutex<Vec<Sink>>>,
    open: Arc<AtomicUsize>,
    copies: Arc<Mutex<Vec<InputEvent>>>,
}

struct Open(Arc<AtomicUsize>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Module for Sticks {
    fn name(&self) -> &'static str {
        "sticks"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability { name: "sticks.listen", describe: |_| Ok(Text::new("listen")), risk: |_| Risk::High }]
    }

    fn ops(&self) -> &'static [Op] {
        &[]
    }

    fn events(&self) -> &'static [EventSource] {
        &[EventSource { name: "sticks", needs: Some("sticks.listen"), live: true }]
    }

    fn subscribe(&self, _: &str, _: &Json, _: &Caller, sink: Sink) -> Result<Box<dyn Any + Send>, HostError> {
        self.open.fetch_add(1, Ordering::SeqCst);
        self.sinks.lock().unwrap().push(sink);
        Ok(Box::new(Open(self.open.clone())))
    }

    fn observes_input(&self, _: u64) -> bool {
        true
    }

    fn call(&self, op: &str, _: &Json, _: &Caller) -> Result<Json, HostError> {
        Err(HostError::invalid(op))
    }

    fn input(&self, _: u64, event: &InputEvent) {
        self.copies.lock().unwrap().push(event.clone());
    }
}

fn until(what: &str, holds: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !holds() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

const LISTENER: &str = "let got = []; let stop; let state = 'starting'; return plain({
    start() { stop = sct.listen('sticks', (batch) => { state = 'on'; got.push(...batch.map((e) => e.type + (e.n ?? ''))) }, null,
        (error) => { state = error.kind }) },
    onMessage() { stop() },
    view: () => ({ t: 'text', p: { value: state + ' ' + got.join(' ') }, c: [] }) })";

#[test]
fn live_events_only_while_the_page_has_the_keyboard() {
    let (bench, sticks) = (bench(), Sticks::default());
    let modules = bench.modules.clone().with(sticks.clone());
    let page = Page::script(&plain(LISTENER), manifest(&json!([{ "name": "sticks.listen" }])), &modules).unwrap();
    page.wait_text("on reset").unwrap();
    until("closed without focus", || sticks.open.load(Ordering::SeqCst) == 0);
    assert!(!page.session.listening());
    let send = |event: Json| sticks.sinks.lock().unwrap().iter().for_each(|sink| sink.send(event.clone()));
    send(json!({ "type": "early" }));

    page.session.focus(true);
    until("opened", || sticks.open.load(Ordering::SeqCst) == 1 && page.session.listening());
    send(json!({ "type": "press", "n": 1 }));
    for n in 0..1000 {
        sticks.sinks.lock().unwrap().last().unwrap().latest("x", json!({ "type": "axis", "n": n }));
    }
    send(json!({ "type": "release", "n": 1 }));
    let node = page.wait_text("release1").unwrap();
    // Each once, though every sink got it: those of earlier runs are dead.
    assert!(node.outline().contains("on reset press1") && !node.outline().contains("early"), "{}", node.outline());
    let node = page.wait_text("axis999").unwrap();
    assert!(node.outline().matches("axis").count() < 50, "{}", node.outline());

    page.session.focus(false);
    assert!(!page.session.listening());
    send(json!({ "type": "late" }));
    page.wait(|node| node.outline().matches("reset").count() == 2).unwrap();
    until("closed on blur", || sticks.open.load(Ordering::SeqCst) == 0);
    assert!(!page.session.page().unwrap().outline().contains("late"));

    page.session.focus(true);
    until("opened again", || sticks.open.load(Ordering::SeqCst) == 1);
    page.session.message(&json!(null), "");
    until("unsubscribed", || sticks.open.load(Ordering::SeqCst) == 0);
    assert!(!page.session.listening());
}

#[test]
fn live_events_end_with_the_page() {
    for end in [|page: &Page| page.session.close(), |page: &Page| page.session.message(&json!("crash"), "")] {
        let (bench, sticks) = (bench(), Sticks::default());
        let modules = bench.modules.clone().with(sticks.clone());
        let script = plain(&LISTENER.replace("onMessage() { stop() }", "onMessage() { for (;;) {} }"));
        // One that may not loop without end.
        let (rights, bounds) = (manifest(&json!([{ "name": "sticks.listen" }])), Bounds::default());
        let page = Page::script_within(&script, rights, &modules, Kind::Overlay, bounds).unwrap();
        page.wait_text("on").unwrap();
        page.session.focus(true);
        until("opened", || sticks.open.load(Ordering::SeqCst) == 1);
        end(&page);
        until("closed", || sticks.open.load(Ordering::SeqCst) == 0);
    }
}

#[test]
fn events_need_their_capability() {
    let bench = bench();
    let modules = bench.modules.clone().with(Sticks::default());
    let page = Page::script(&plain(LISTENER), manifest(&json!([])), &modules).unwrap();
    page.wait_text("denied").unwrap();
}

#[test]
fn a_flood_of_events_becomes_a_reset() {
    let (bench, sticks) = (bench(), Sticks::default());
    let modules = bench.modules.clone().with(sticks.clone());
    // Busy for a second, so that events pile up.
    let busy = "onMessage() { const end = Date.now() + 800; while (Date.now() < end) {} }";
    let script = plain(&LISTENER.replace("onMessage() { stop() }", busy));
    let page = Page::script(&script, manifest(&json!([{ "name": "sticks.listen" }])), &modules).unwrap();
    page.wait_text("on reset").unwrap();
    page.session.focus(true);
    until("opened", || page.session.listening() && sticks.open.load(Ordering::SeqCst) == 1);
    page.session.message(&json!(null), "");
    std::thread::sleep(Duration::from_millis(100));
    let sink = sticks.sinks.lock().unwrap().last().unwrap().clone();
    for _ in 0..5_000 {
        sink.send(json!({ "type": "press" }));
    }
    let node = page.wait_text("press").unwrap();
    assert_eq!(node.outline().matches("reset").count(), 2);
    assert!(node.outline().matches("press").count() < 1_000);
}

#[test]
fn what_is_typed_is_not_copied() {
    let (bench, sticks) = (bench(), Sticks::default());
    let modules = bench.modules.clone().with(sticks.clone());
    let page = Page::script(&plain(LISTENER), manifest(&json!([{ "name": "sticks.listen" }])), &modules).unwrap();
    page.session.focus(true);
    let key = |code: &str, down| InputEvent::Key { code: code.into(), down };
    for (event, typing) in [
        (key("KeyA", true), false),
        (key("KeyA", false), true),
        (key("KeyP", true), true),
        (key("KeyP", false), true),
        (key("KeyQ", true), true),
        (key("KeyQ", false), false),
    ] {
        page.session.input(&event, typing);
    }
    assert_eq!(*sticks.copies.lock().unwrap(), [key("KeyA", true), key("KeyA", false)]);
}

/// A button that calls `op` and says how it ended.
fn one_call(op: &str, args: &Json) -> String {
    format!(
        "(() => {{ {PLAIN} let shown = ''; const go = async () => {{
            try {{ await sct.call('{op}', {args}); shown = 'done' }} catch (error) {{ shown = error.kind }} }};
            return plain({{ view: () => ({{ t: 'button', p: {{ label: shown, key: 'go', onPress: go }}, c: [] }}) }}) }})()"
    )
}

#[test]
fn only_folders_the_launcher_wants_are_made() {
    let folder = tempfile::tempdir().unwrap();
    let wanted = folder.path().join("StarCitizen/LIVE");
    let app = Arc::new(FakeApp { missing: vec![wanted.clone()], ..FakeApp::default() });
    let (web, data) = (Arc::new(FakeWeb::default()), folder.path().join("data"));
    let modules = modules(&(app as _), &data, web, Arc::new(NoElevation), &AppEvents::default());
    let rights = json!([{ "name": "repair.folders" }]);
    for (path, end) in [(folder.path().join("other"), "invalid"), (wanted.clone(), "done")] {
        let script = one_call("repair.makeFolder", &json!({ "path": path }));
        let page = Page::script(&script, manifest(&rights), &modules).unwrap();
        page.wait(|_| true).unwrap();
        page.press("go").unwrap();
        page.wait(|node| node.text("label") == end).unwrap();
        assert_eq!(path.is_dir(), end == "done");
    }
}

#[cfg(unix)]
#[test]
fn anti_cheat_is_removed_with_rights_if_need_be() {
    use std::os::unix::fs::PermissionsExt;
    for (yes, end) in [(false, "cancelled"), (true, "done")] {
        let bench = bench();
        let game = bench.folder.path().join("LIVE");
        std::fs::create_dir(game.join("EasyAntiCheat")).unwrap();
        std::fs::set_permissions(&game, PermissionsExt::from_mode(0o555)).unwrap();
        if std::fs::write(game.join("probe"), "").is_ok() {
            return; // Root may write anyway.
        }
        let prompt = Arc::new(Prompt { yes, asked: Mutex::default() });
        let data = bench.folder.path().join("data");
        let modules =
            modules(&(bench.app.clone() as _), &data, bench.web.clone(), prompt.clone(), &AppEvents::default());
        let rights = json!([{ "name": "repair.anti-cheat" }]);
        let script = one_call("repair.removeAntiCheat", &json!({}));
        let page = Page::script(&script, manifest(&rights), &modules).unwrap();
        page.wait(|_| true).unwrap();
        page.press("go").unwrap();
        page.wait(|node| node.text("label") == end).unwrap();
        assert_eq!(*prompt.asked.lock().unwrap(), ["open"]);
        assert_eq!(game.join("EasyAntiCheat").exists(), !yes);
        std::fs::set_permissions(&game, PermissionsExt::from_mode(0o755)).unwrap();
    }
}

/// Makes texts that only have a name in the script.
struct Library;

impl Module for Library {
    fn name(&self) -> &'static str {
        "library"
    }

    fn capabilities(&self) -> Vec<Capability> {
        Vec::new()
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "open", needs: None }, Op { name: "draw", needs: None }]
    }

    fn call(&self, op: &str, _: &Json, caller: &Caller) -> Result<Json, HostError> {
        if op == "draw" {
            return Ok(caller.keep(Content::Image(Arc::new(Raster { width: 2, height: 1, rgba: vec![0; 8] }))).into());
        }
        Ok(caller.keep(Content::Text { text: "a large text".into(), language: Some("xml") }).into())
    }
}

#[test]
fn only_a_kept_picture_is_copied() {
    let bench = bench();
    let script = &plain(
        "const shown = []; const go = async () => {
        for (const image of [await sct.call('library.open'), 'native:9', await sct.call('library.draw')])
            try { await sct.call('clipboard.write', { image }); shown.push('done') } catch (error) { shown.push(error.kind) } };
        return plain({ view: () => ({ t: 'button', p: { label: shown.join(' '), key: 'go', onPress: go }, c: [] }) })",
    );
    let modules = bench.modules.clone().with(Library);
    let page = Page::script(script, manifest(&json!([{ "name": "clipboard.write" }])), &modules).unwrap();
    page.wait(|_| true).unwrap();
    page.press("go").unwrap();
    page.wait(|node| node.text("label") == "missing missing done").unwrap();
    assert_eq!(bench.app.asked(), ["copy a picture of 2 by 1"]);
}

#[test]
fn a_kept_text_is_the_pages_until_it_lets_go() {
    let script = &plain(
        "let name = ''; return plain({
        start: async () => { name = await sct.call('library.open') },
        view: () => ({ t: 'button', p: { label: name, key: 'go', onPress: async () => {
            await sct.call('content.release', { name }); name = 'gone' } }, c: [] }) })",
    );
    let modules = Modules::default().with(Library);
    let page = || Page::script(script, manifest(&json!([])), &modules).unwrap();
    let (one, other) = (page(), page());
    one.wait(|node| node.text("label") == "native:1").unwrap();
    other.wait(|node| node.text("label") == "native:1").unwrap();
    assert!(matches!(one.session.kept("native:1"), Some(Content::Text { text, .. }) if &*text == "a large text"));
    one.press("go").unwrap();
    one.wait(|node| node.text("label") == "gone").unwrap();
    assert!(one.session.kept("native:1").is_none());
    assert!(other.session.kept("native:1").is_some());
    other.session.close();
    let end = Instant::now() + Duration::from_secs(5);
    while other.session.kept("native:1").is_some() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(other.session.kept("native:1").is_none());
}

/// Files of other programs in the local code page: what a plugin doesn't touch
/// stays as it is.
#[test]
fn what_is_not_utf8_comes_back_as_it_was() {
    let bench = bench();
    let file = bench.folder.path().join("LIVE/logs/gbk.cfg");
    std::fs::write(&file, b"; \xd6\xd0\xce\xc4\r\na = 1\r\n").unwrap();
    let rights = json!([
        { "name": "files.read", "scope": "game", "paths": ["logs/*"] },
        { "name": "files.write", "scope": "game", "paths": ["logs/*"] },
    ]);
    let body = "const at = { scope: 'game', path: 'logs/gbk.cfg' }
        const text = await sct.call('files.readText', at)
        await sct.call('files.writeText', { ...at, text: text.replace('a = 1', 'a = 2') })";
    let result = run(&bench, &rights, body);
    assert!(result.starts_with("done"), "{result}");
    assert_eq!(std::fs::read(&file).unwrap(), b"; \xd6\xd0\xce\xc4\r\na = 2\r\n");
}

/// The app asks before it closes such a page.
#[test]
fn a_page_says_what_is_unsaved() {
    let bench = bench();
    let script = plain(
        "let dirty = false
        const flip = async () => { dirty = !dirty; await sct.call('plugin.unsaved', { unsaved: dirty }) }
        return plain({ view: () => ({ t: 'button', p: { label: 'flip', onPress: flip }, c: [] }) })",
    );
    let page = Page::script(&script, manifest(&json!([])), &bench.modules).unwrap();
    page.wait(|node| node.text("label") == "flip").unwrap();
    for wanted in [true, false, true] {
        page.press("flip").unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while page.session.unsaved() != wanted {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
