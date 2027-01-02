//! Running plugins without a window: for this crate's tests, for those of
//! native modules, and for `examples/headless.rs`.

use crate::canvas::Metrics;
use crate::manifest::Manifest;
use crate::module::Text;
use crate::modules::Modules;
use crate::native::{AppEvents, Http, Request, Response, modules};
use crate::package::Package;
use crate::pictures::Raster;
use crate::places::{App, Chord, Elevate, Install, NoElevation, Pick, Pressed, SharedApp};
use crate::session::{Bounds, Kind, Script, Session, Start, State, language};
use crate::signing::{Keys, Signer, Statement, Subject, sha512};
use crate::tree::Node;
use crate::{ErrorKind, HostError};
use serde_json::{Value as Json, json};
use std::any::Any;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// For tests about the host and not the page: `plain({ start, view, onMessage })`
/// is a component that is drawn again every few milliseconds, so that a script
/// can keep what it shows in plain variables.
pub const PLAIN: &str = "const plain = (page) => () => {
    const [, again] = sct.ui.useState(0);
    sct.ui.useEffect(() => {
        if (page.onMessage) sct.listen('message', (batch) => batch.forEach((each) => page.onMessage(each.message, each.from)));
        Promise.resolve(page.start?.()).catch((error) => console.error(error));
        const soon = () => setTimeout(() => { again((n) => n + 1); soon() }, 10);
        soon();
    }, []);
    return page.view();
};";

type OnServer = Box<dyn Fn(&str) + Send + Sync>;

/// An app that writes down what it is asked to do.
#[derive(Default)]
pub struct FakeApp {
    pub locale: Mutex<String>,
    pub game: Option<PathBuf>,
    pub launcher: Option<PathBuf>,
    pub shaders: Option<PathBuf>,
    pub missing: Vec<PathBuf>,
    /// What the user picks next.
    pub picks: Mutex<Vec<PathBuf>>,
    pub asked: Mutex<Vec<String>>,
    /// What plugins listen to, with what to call.
    pub hotkeys: Mutex<Vec<(String, Pressed)>>,
    /// What the user does when a plugin wants to start its server.
    pub on_server: Mutex<Option<OnServer>>,
}

impl FakeApp {
    fn ask(&self, what: String) {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).push(what);
    }

    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl App for FakeApp {
    fn version(&self) -> String {
        "4.0.0".into()
    }

    fn language(&self) -> String {
        let locale = self.locale.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if locale.is_empty() { "en".into() } else { locale }
    }

    fn installs(&self) -> Vec<Install> {
        self.game.iter().map(|path| Install { path: path.clone(), channel: "LIVE".into() }).collect()
    }

    fn missing_installs(&self) -> Vec<PathBuf> {
        self.missing.clone()
    }

    fn launcher_folder(&self) -> Option<PathBuf> {
        self.launcher.clone()
    }

    fn shader_folder(&self) -> Option<PathBuf> {
        self.shaders.clone()
    }

    fn toast(&self, _plugin: &str, message: &str, tone: &str) {
        self.ask(format!("toast {tone}: {message}"));
    }

    fn play_sound(&self, _plugin: &str, sound: &[u8], volume: f32) -> Result<(), HostError> {
        self.ask(format!("sound of {} bytes at {volume}", sound.len()));
        Ok(())
    }

    fn hotkey(&self, _plugin: &str, keys: &Chord, pressed: Pressed) -> Result<Box<dyn Any + Send>, HostError> {
        self.hotkeys.lock().unwrap_or_else(PoisonError::into_inner).push((keys.to_string(), pressed));
        Ok(Box::new(()))
    }

    fn notify(&self, _plugin: &str, title: &str, body: &str) {
        self.ask(format!("notify {title}: {body}"));
    }

    fn copy(&self, text: &str) {
        self.ask(format!("copy {text}"));
    }

    fn copy_image(&self, image: &Raster) -> Result<(), HostError> {
        self.ask(format!("copy a picture of {} by {}", image.width, image.height));
        Ok(())
    }

    fn open_url(&self, url: &str) {
        self.ask(format!("open {url}"));
    }

    fn reveal(&self, path: PathBuf) {
        self.ask(format!("reveal {}", path.display()));
    }

    fn ask_server(&self, plugin: &str) {
        self.ask(format!("server of {plugin}"));
        if let Some(answer) = &*self.on_server.lock().unwrap_or_else(PoisonError::into_inner) {
            answer(plugin);
        }
    }

    fn ask_phone_actions(&self, plugin: &str) {
        self.ask(format!("phone actions of {plugin}"));
    }

    fn show_pairing(&self, plugin: &str) {
        self.ask(format!("pairing for {plugin}"));
    }

    fn pick(&self, _what: Pick) -> Option<PathBuf> {
        self.picks.lock().unwrap_or_else(PoisonError::into_inner).pop()
    }
}

/// Status, headers, body.
type Answer = (u16, Vec<(String, String)>, Vec<u8>);

/// Answers from a list of addresses; everything else is not found.
#[derive(Default)]
pub struct FakeWeb(pub Mutex<BTreeMap<String, Answer>>);

impl FakeWeb {
    pub fn put(&self, url: &str, body: impl Into<Vec<u8>>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).insert(url.into(), (200, Vec::new(), body.into()));
    }

    pub fn redirect(&self, url: &str, to: &str) {
        let location = vec![("location".into(), to.into())];
        self.0.lock().unwrap_or_else(PoisonError::into_inner).insert(url.into(), (302, location, Vec::new()));
    }
}

impl Http for FakeWeb {
    fn send(&self, request: &Request) -> Result<Response, HostError> {
        let pages = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (status, headers, body) = pages.get(request.url.as_str()).cloned().unwrap_or((404, Vec::new(), Vec::new()));
        if body.len() as u64 > request.limit {
            return Err(HostError::new(ErrorKind::Limit, "too large"));
        }
        Ok(Response { status, headers, body })
    }
}

/// Signs as the CI does, with keys made from a number: for tests only.
pub struct TestKey {
    pub id: String,
    lattice: ml_dsa::SigningKey<ml_dsa::MlDsa87>,
    hash: slh_dsa::SigningKey<slh_dsa::Sha2_256s>,
}

impl TestKey {
    pub fn new(number: u8) -> Self {
        Self {
            id: format!("test-{number}"),
            lattice: ml_dsa::SigningKey::from_seed(&[number; 32].into()),
            hash: slh_dsa::SigningKey::slh_keygen_internal(&[number; 32], &[!number; 32], &[number ^ 85; 32]),
        }
    }

    /// For [`Keys::from_json`], under a channel.
    pub fn public(&self) -> Json {
        use base64::Engine as _;
        let base64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let hash = slh_dsa::signature::Keypair::verifying_key(&self.hash).to_bytes();
        json!({
            "ML-DSA-87": { &self.id: base64(&self.lattice.expanded_key().verifying_key().encode()) },
            "SLH-DSA-SHA2-256s": { &self.id: base64(&hash) },
        })
    }

    pub fn statement(&self, subject: Subject, content: &[u8]) -> Statement {
        let signer = |algorithm: &str| Signer { algorithm: algorithm.into(), key: self.id.clone() };
        let signatures = vec![signer("ML-DSA-87"), signer("SLH-DSA-SHA2-256s")];
        Statement { subject, sha512: sha512(content), size: content.len() as u64, signatures }
    }

    pub fn sign(&self, subject: Subject, content: &[u8]) -> Vec<u8> {
        let context = subject.context();
        let statement = serde_json::to_vec(&self.statement(subject, content)).expect("plain data");
        self.sign_raw(&statement, context, content)
    }

    /// Both signatures, in order.
    pub fn signatures(&self, message: &[u8], context: &[u8]) -> [Vec<u8>; 2] {
        let lattice = self.lattice.expanded_key().sign_deterministic(message, context).expect("a short context");
        let hash = self.hash.try_sign_with_context(message, context, None).expect("a short context");
        [lattice.encode().to_vec(), hash.to_bytes().to_vec()]
    }

    pub fn sign_raw(&self, statement: &[u8], context: &[u8], content: &[u8]) -> Vec<u8> {
        let [lattice, hash] = self.signatures(statement, context);
        let length = (statement.len() as u32).to_le_bytes();
        [b"SCTSIGN1", &length[..], statement, &lattice, &hash, content].concat()
    }
}

/// Keys of their own for both channels.
pub fn test_keys(stable: &TestKey, beta: &TestKey) -> Keys {
    Keys::from_json(&json!({ "stable": stable.public(), "beta": beta.public() }).to_string()).expect("fitting keys")
}

/// What a package holds, as [`crate::package`] describes it.
pub fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let packed = |data: &[u8]| {
        // With less, zlib-rs makes what can't be packed a twentieth larger.
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(3));
        gzip.write_all(data).and_then(|()| gzip.finish()).expect("memory")
    };
    let members = files.iter().flat_map(|(name, data)| {
        let first = (name.to_string(), packed(&data[..data.len().min(1 << 20)]));
        let more = data.chunks(1 << 20).enumerate().skip(1);
        std::iter::once(first).chain(more.map(move |(at, data)| (format!("{name}/{at}"), packed(data))))
    });
    raw_archive(members.collect())
}

/// A tar of these, as they are.
pub fn raw_archive(members: Vec<(String, Vec<u8>)>) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, data) in members {
        let mut header = tar::Header::new_ustar();
        // Not `set_path`, which refuses what tests need.
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append(&header, data.as_slice()).expect("memory");
    }
    tar.into_inner().expect("memory")
}

/// A plugin's page under test.
pub struct Page {
    pub session: Session,
    pub package: Arc<Package>,
}

/// Knows what the app's helper can do, and does none of it.
struct Helper;

impl Elevate for Helper {
    fn operations(&self) -> Vec<(&'static str, Text)> {
        let names = ["set-hosts", "set-nvme-sector-size", "install-anti-cheat", "launch-rsi-launcher"];
        names.map(|name| (name, Text::default())).to_vec()
    }

    fn run(&self, operation: &str, args: &Json) -> Result<Json, HostError> {
        NoElevation.run(operation, args)
    }
}

impl Page {
    /// Runs a built folder (`dist/<id>`). `extend` adds native modules.
    pub fn open(
        folder: &Path,
        app: SharedApp,
        data: &Path,
        extend: impl FnOnce(Modules) -> Modules,
    ) -> Result<Self, String> {
        let modules =
            extend(modules(&app, data, Arc::new(FakeWeb::default()), Arc::new(Helper), &AppEvents::default()));
        let package = Arc::new(Package::from_folder(folder, &modules).map_err(|error| error.to_string())?);
        let script = Script::File(package.manifest.main.clone());
        let session =
            start(&package, script, language(&package, &app.language()), modules, Kind::Page, Bounds::default())?;
        Ok(Self { session, package })
    }

    /// That of a package, in English.
    pub fn of(package: Arc<Package>, modules: &Modules) -> Result<Self, String> {
        let script = Script::File(package.manifest.main.clone());
        let session =
            start(&package, script, language(&package, "en"), modules.clone(), Kind::Page, Bounds::default())?;
        Ok(Self { session, package })
    }

    /// A page from a script alone: an expression with `view`.
    pub fn script(script: &str, manifest: Json, modules: &Modules) -> Result<Self, String> {
        Self::script_within(script, manifest, modules, Kind::Page, Bounds::default())
    }

    /// As another kind of script, or with other bounds than the app's.
    pub fn script_within(
        script: &str,
        manifest: Json,
        modules: &Modules,
        kind: Kind,
        bounds: Bounds,
    ) -> Result<Self, String> {
        let manifest = Manifest::parse(manifest.to_string().as_bytes(), modules).map_err(|error| error.to_string())?;
        let language = json!({ "locale": "en", "direction": "ltr", "messages": [] });
        let bundle = Script::Js(format!("const __plugin = {{ default: {script} }};").into());
        let package = Arc::new(Package::bare(manifest));
        let session = start(&package, bundle, language, modules.clone(), kind, bounds)?;
        Ok(Self { session, package })
    }

    /// A page from a WebAssembly module.
    pub fn wasm(module: &[u8], manifest: Json, modules: &Modules) -> Result<Self, String> {
        let manifest = Manifest::parse(manifest.to_string().as_bytes(), modules).map_err(|error| error.to_string())?;
        let language = json!({ "locale": "en", "direction": "ltr", "messages": [] });
        let package = Arc::new(Package::bare(manifest));
        let session =
            start(&package, Script::Wasm(module.into()), language, modules.clone(), Kind::Page, Bounds::default())?;
        Ok(Self { session, package })
    }

    /// Waits until the page is as asked, or gives what there is instead.
    pub fn wait(&self, what: impl Fn(&Node) -> bool) -> Result<Arc<Node>, String> {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let page = self.session.page();
            if let Some(page) = page.as_ref().filter(|page| what(page)) {
                return Ok(page.clone());
            }
            let state = self.session.state();
            if matches!(state, State::Stopped(_)) || Instant::now() > end {
                let page = page.map(|page| page.outline()).unwrap_or_default();
                return Err(format!("{state:?}\n{page}\n{}", self.session.log().join("\n")));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Until this text is on the page.
    pub fn wait_text(&self, text: &str) -> Result<Arc<Node>, String> {
        self.wait(|page| page.outline().contains(text)).map_err(|error| format!("no {text:?}: {error}"))
    }

    /// Presses what has this label, or this `key`.
    pub fn press(&self, label: &str) -> Result<(), String> {
        self.act(label, &["onPress"], Vec::new())
    }

    /// Runs a handler with a value: `onChange` of an input, `onSelect`.
    pub fn change(&self, label: &str, value: Json) -> Result<(), String> {
        self.act(label, &["onChange", "onSelect"], vec![value])
    }

    fn act(&self, label: &str, handlers: &[&str], args: Vec<Json>) -> Result<(), String> {
        let page = self.session.page().ok_or("no page")?;
        let named = |node: &Node| {
            ["label", "key", "title", "value", "help"].iter().any(|name| node.text(name) == label)
                || node.children.iter().any(|child| child.kind == "text" && child.text("value") == label)
        };
        let has = |node: &Node| handlers.iter().find_map(|name| node.handler(name)).filter(|_| !node.flag("disabled"));
        let found = page.find(&|node| named(node) && has(node).is_some());
        let handler = found.and_then(has).ok_or_else(|| format!("nothing {label:?} on\n{}", page.outline()))?;
        self.session.press(handler, args, true);
        Ok(())
    }
}

fn start(
    package: &Arc<Package>,
    script: Script,
    language: Json,
    modules: Modules,
    kind: Kind,
    bounds: Bounds,
) -> Result<Session, String> {
    let manifest = &package.manifest;
    let plugin = json!({ "id": manifest.id, "version": manifest.version, "channel": "dev" });
    let start = Start {
        plugin: manifest.id.clone(),
        script,
        info: json!({
            "version": "4.0.0",
            "api": manifest.api.spoken().as_ref().map(ToString::to_string),
            "platform": std::env::consts::OS,
            "plugin": plugin,
            "view": (!matches!(kind, Kind::Worker(_))).then_some(manifest.view.kind),
            "worker": matches!(kind, Kind::Worker(_)).then_some("test"),
            "size": manifest.view.size(),
        }),
        language,
        rights: manifest.rights(),
        modules,
        package: package.clone(),
        metrics: Arc::new(Metrics::new(&[])),
        kind,
        wake: Arc::new(|| {}),
        hears: Arc::new(|_| true),
        between: Arc::new(|op, _| Err(HostError::new(ErrorKind::Unavailable, format!("no {op} in a test")))),
    };
    Session::start_within(start, bounds).map_err(|error| error.to_string())
}
