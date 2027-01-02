//! Installing, updating, switching channels, consent, and workers, against a
//! catalogue served from memory.

#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::catalogue::{FetchError, index_path};
use sctoolbox_plugins::download::Progress;
use sctoolbox_plugins::manifest::{EventName, Misfit};
use sctoolbox_plugins::package::Refusal;
use sctoolbox_plugins::places::{App, NoElevation};
use sctoolbox_plugins::signing::Subject;
use sctoolbox_plugins::store::{Config, InstallError, Item, Problem, WorkerState};
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, TestKey, archive, test_keys};
use sctoolbox_plugins::{Channel, Plugins, Session, State};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

static STABLE: LazyLock<TestKey> = LazyLock::new(|| TestKey::new(1));
static BETA: LazyLock<TestKey> = LazyLock::new(|| TestKey::new(2));
const BASE: &str = "https://plugins.example.org/download";
const PAGE: &str = "var __plugin = { default: () => 'v' + sct.info.plugin.version };";

struct Bench {
    folder: tempfile::TempDir,
    app: Arc<FakeApp>,
    web: Arc<FakeWeb>,
    /// What each channel offers, as packages with their manifests.
    offered: Mutex<BTreeMap<&'static str, Json>>,
    /// The channel of a beta of the app.
    only: Option<Channel>,
}

fn bench() -> Bench {
    Bench {
        folder: tempfile::tempdir().unwrap(),
        app: Arc::default(),
        web: Arc::default(),
        offered: Mutex::default(),
        only: None,
    }
}

fn key(channel: Channel) -> &'static TestKey {
    if channel == Channel::Beta { &BETA } else { &STABLE }
}

fn manifest(version: &str, channel: Channel, capabilities: &Json) -> Json {
    json!({
        "id": "test", "name": { "en": "Test", "zh-CN": "测试" }, "description": { "en": "Test" }, "version": version,
        "api": "1.0", "icon": "puzzle", "author": "test", "main": "main.js", "channel": channel.name(), "capabilities": capabilities,
    })
}

fn signed(manifest: &Json, channel: Channel, scripts: &[(&str, &str)]) -> Vec<u8> {
    let text = manifest.to_string();
    let scripts = scripts.iter().map(|(name, script)| (*name, script.as_bytes()));
    let files: Vec<_> = [("manifest.json", text.as_bytes())].into_iter().chain(scripts).collect();
    let version = manifest["version"].as_str().unwrap().parse().unwrap();
    key(channel).sign(Subject::Plugin { id: "test".into(), version, channel }, &archive(&files))
}

fn sha512(data: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha512::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Bench {
    fn open(&self) -> Plugins {
        Plugins::open(Config {
            folder: self.folder.path().join("plugins"),
            bundled: Some(self.folder.path().join("app")),
            app: self.app.clone(),
            http: self.web.clone(),
            elevate: Arc::new(NoElevation),
            keys: test_keys(&STABLE, &BETA),
            base: BASE.into(),
            only: self.only,
            extend: Box::new(|modules| modules),
            changed: Arc::new(|| {}),
        })
    }

    fn index(&self, channel: Channel, serial: u64, expires: u64, plugins: &Json) {
        let content = json!({ "plugins": plugins }).to_string();
        let file = key(channel).sign(Subject::Index { channel, serial, expires }, content.as_bytes());
        self.web.put(&format!("{BASE}/{}", index_path(channel)), file);
    }

    /// Releases a version: the package and an index with only it.
    fn release(&self, channel: Channel, serial: u64, manifest: &Json, scripts: &[(&str, &str)]) -> Vec<u8> {
        let file = signed(manifest, channel, scripts);
        let tag = format!("test-{}", manifest["version"].as_str().unwrap());
        let name = format!("{tag}/test.sctplug");
        self.web.put(&format!("{BASE}/{name}"), file.clone());
        let entry = json!({ "id": "test", "version": manifest["version"], "name": manifest["name"],
            "description": manifest["description"], "author": "test", "file": name, "sha512": sha512(&file),
            "size": file.len(), "capabilities": manifest["capabilities"], "api": manifest["api"], "icon": "puzzle",
            "source": manifest.get("source").unwrap_or(&json!("open")), "iconFile": picture(&format!("{tag}/icon.svg"), ICON), "screenshot": picture(&format!("{tag}/screenshot.jpg"), SHOT) });
        self.index(channel, serial, u64::MAX, &json!([entry]));
        self.offered.lock().unwrap().insert(channel.name(), entry);
        file
    }

    fn simple(&self, channel: Channel, serial: u64, version: &str, capabilities: &Json) -> Vec<u8> {
        self.release(channel, serial, &manifest(version, channel, capabilities), &[("main.js", PAGE)])
    }

    fn package(&self) -> std::path::PathBuf {
        self.folder.path().join("plugins/packages/test.sctplug")
    }
}

const ICON: &[u8] = b"<svg/>";
const SHOT: &[u8] = b"a page";

fn picture(file: &str, content: &[u8]) -> Json {
    json!({ "file": file, "sha512": sha512(content) })
}

#[test]
fn an_update_that_closes_the_source_asks() {
    let bench = bench();
    let release = |serial, version: &str, source: &str| {
        let mut manifest = manifest(version, Channel::Stable, &json!([]));
        manifest["main"] = json!("main.wasm");
        manifest["source"] = json!(source);
        if source == "closed" {
            manifest["closedReason"] =
                json!({ "zh-CN": "理由", "zh-TW": "理由", "en": "Why", "ja": "理由", "ru": "Зачем" });
        }
        bench.release(Channel::Stable, serial, &manifest, &[("main.wasm", "")]);
    };
    release(1, "1.0.0", "open");
    let plugins = bench.open();
    install(&plugins, Channel::Stable);
    for (serial, version, source, asks) in
        [(2, "1.1.0", "open", false), (3, "1.2.0", "closed", true), (4, "1.3.0", "closed", false)]
    {
        release(serial, version, source);
        plugins.refresh(Channel::Stable).unwrap();
        let offer = plugins.offer("test", Channel::Stable, &Progress::default()).unwrap();
        assert_eq!((offer.asks(), offer.closes), (asks, asks), "{version}");
        plugins.install(offer, false).unwrap();
    }
}

#[test]
fn a_picture_comes_from_the_net_once_and_is_the_one_the_index_names() {
    let bench = bench();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    let plugins = bench.open();
    let release = plugins.refresh(Channel::Stable).unwrap().plugins[0].clone();
    let url = |name: &str| format!("{BASE}/test-1.0.0/{name}");
    bench.web.put(&url("icon.svg"), b"<svg>another</svg>");
    assert!(plugins.offered_picture(&release.icon_file).is_err());
    bench.web.put(&url("screenshot.jpg"), SHOT);
    assert_eq!(plugins.offered_picture(&release.screenshot).unwrap(), SHOT);
    // Shown without its package: that is fetched when it is wanted.
    bench.web.0.lock().unwrap().clear();
    assert_eq!(plugins.offered_picture(&release.screenshot).unwrap(), SHOT);
}

#[test]
fn an_index_that_is_being_replaced_is_asked_for_again() {
    let bench = bench();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    let url = format!("{BASE}/{}", index_path(Channel::Stable));
    let index = bench.web.0.lock().unwrap().remove(&url).unwrap();
    let plugins = bench.open();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            bench.web.0.lock().unwrap().insert(url.clone(), index);
        });
        assert_eq!(plugins.refresh(Channel::Stable).unwrap().plugins.len(), 1);
    });
    // One that stays away is a failure.
    bench.web.0.lock().unwrap().remove(&url);
    let gone = plugins.refresh(Channel::Stable).err().unwrap();
    assert!(matches!(&gone, InstallError::Fetch(FetchError::Offline(why)) if why.contains("404")), "{gone}");
}

#[test]
fn an_entry_names_only_files_of_its_own_release() {
    let bench = bench();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    let entry = bench.offered.lock().unwrap()["stable"].clone();
    let plugins = bench.open();
    let fetch = |change: &dyn Fn(&mut Json)| {
        let mut entry = entry.clone();
        change(&mut entry);
        bench.index(Channel::Stable, 2, u64::MAX, &json!([entry]));
        plugins.refresh(Channel::Stable)
    };
    // Signed once more, with a new key.
    assert!(fetch(&|entry| entry["file"] = json!("test-1.0.0_stable-2028/test.sctplug")).is_ok());
    for path in [
        "test-1.0.1/test.sctplug",
        "test-1.0.0-beta.1/a",
        "test-1.0.0_/a",
        "test-1.0.0/",
        "test-1.0.0/../a",
        "a",
        "test-1.0.0/b/a",
    ] {
        assert!(fetch(&|entry| entry["file"] = json!(path)).is_err(), "{path}");
        assert!(fetch(&|entry| entry["iconFile"]["file"] = json!(path)).is_err(), "{path}");
    }
}

fn only(plugins: &Plugins) -> Item {
    plugins.list().pop().unwrap()
}

fn version(plugins: &Plugins) -> String {
    only(plugins).package.unwrap().manifest.version.to_string()
}

fn install(plugins: &Plugins, channel: Channel) {
    plugins.refresh(channel).unwrap();
    plugins.install(plugins.offer("test", channel, &Progress::default()).unwrap(), false).unwrap();
}

/// Waits for the page's text.
fn shows(plugins: &Plugins, text: &str) -> Arc<Session> {
    let page = plugins.page("test", Arc::new(|| {})).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while !page.page().is_some_and(|page| page.outline().contains(text)) {
        assert!(Instant::now() < end, "no {text:?}: {:?} {:?}", page.page(), page.log());
        std::thread::sleep(Duration::from_millis(5));
    }
    page
}

#[test]
fn install_run_and_open_again() {
    let bench = bench();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([{ "name": "game.info" }]));
    let plugins = bench.open();
    assert!(plugins.list().is_empty());
    plugins.refresh(Channel::Stable).unwrap();
    let offer = plugins.offer("test", Channel::Stable, &Progress::default()).unwrap();
    assert!(offer.asks() && !offer.is_downgrade());
    assert_eq!(
        offer.shown.iter().map(|(shown, new)| (shown.name.as_str(), *new)).collect::<Vec<_>>(),
        [("game.info", true)]
    );
    // Nothing is installed before the user agrees.
    assert!(plugins.list().is_empty() && !bench.package().exists());
    plugins.install(offer, false).unwrap();
    shows(&plugins, "v1.0.0");
    drop(plugins);
    let plugins = bench.open();
    assert_eq!(only(&plugins).problem, None);
    shows(&plugins, "v1.0.0");
}

#[test]
fn an_installed_package_is_checked_each_time() {
    let bench = bench();
    let mut file = bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    install(&bench.open(), Channel::Stable);
    *file.last_mut().unwrap() ^= 1;
    std::fs::write(bench.package(), file).unwrap();
    let plugins = bench.open();
    assert!(matches!(only(&plugins).problem, Some(Problem::Broken(_))));
    assert!(plugins.page("test", Arc::new(|| {})).is_err());
}

/// A crash may leave it half written. The packages are signed: they say what
/// there was.
#[test]
fn a_damaged_list_is_made_anew_from_the_packages() {
    let bench = bench();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    install(&bench.open(), Channel::Stable);
    let list = bench.folder.path().join("plugins/plugins.json");
    std::fs::write(&list, "{\"plug").unwrap();
    let plugins = bench.open();
    assert_eq!(version(&plugins), "1.0.0");
    assert!(list.with_extension("broken.json").exists());
    drop(plugins);
    assert_eq!(version(&bench.open()), "1.0.0");
}

#[test]
fn what_arrives_has_to_be_what_the_index_names() {
    let bench = bench();
    let plugins = bench.open();
    let mut file = bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    plugins.refresh(Channel::Stable).unwrap();
    file[20] ^= 1;
    let url = format!("{BASE}/test-1.0.0/test.sctplug");
    bench.web.put(&url, file);
    let refused = plugins.offer("test", Channel::Stable, &Progress::default()).err().unwrap();
    assert!(matches!(refused, InstallError::Fetch(FetchError::Refused(_))), "{refused}");
    // A beta package in the stable index, both well signed.
    let beta = signed(&manifest("2.0.0-beta.1", Channel::Beta, &json!([])), Channel::Beta, &[("main.js", PAGE)]);
    let mut entry = bench.offered.lock().unwrap()["stable"].clone();
    entry["sha512"] = json!(sha512(&beta));
    entry["size"] = json!(beta.len());
    entry["version"] = json!("2.0.0-beta.1");
    for picture in ["iconFile", "screenshot"] {
        entry[picture]["file"] = json!("test-2.0.0-beta.1/picture.png");
    }
    entry["file"] = json!("test-2.0.0-beta.1/test.sctplug");
    bench.web.put(&format!("{BASE}/test-2.0.0-beta.1/test.sctplug"), beta);
    bench.index(Channel::Stable, 2, u64::MAX, &json!([entry]));
    plugins.refresh(Channel::Stable).unwrap();
    match plugins.offer("test", Channel::Stable, &Progress::default()).err().unwrap() {
        InstallError::Package(error) => assert_eq!(error.refusal, Refusal::NotAskedFor),
        other => panic!("{other}"),
    }
    assert!(plugins.list().is_empty());
}

#[test]
fn old_expired_and_foreign_indexes_are_refused() {
    let bench = bench();
    bench.index(Channel::Stable, 5, u64::MAX, &json!([]));
    bench.open().refresh(Channel::Stable).unwrap();
    // Also after a restart.
    let plugins = bench.open();
    bench.index(Channel::Stable, 4, u64::MAX, &json!([]));
    let replayed = plugins.refresh(Channel::Stable).err().unwrap();
    assert!(matches!(replayed, InstallError::Fetch(FetchError::Refused(_))));
    bench.index(Channel::Stable, 6, 1_000_000_000, &json!([]));
    assert!(matches!(plugins.refresh(Channel::Stable), Err(InstallError::Fetch(FetchError::Expired))));
    let beta = BETA.sign(Subject::Index { channel: Channel::Beta, serial: 9, expires: u64::MAX }, b"{\"plugins\":[]}");
    bench.web.put(&format!("{BASE}/{}", index_path(Channel::Stable)), beta);
    assert!(matches!(plugins.refresh(Channel::Stable), Err(InstallError::Fetch(FetchError::Refused(_)))));
    assert!(matches!(plugins.refresh(Channel::Beta), Err(InstallError::Fetch(FetchError::Offline(_)))));
}

#[test]
fn what_is_installed_outlives_the_index() {
    let bench = bench();
    let plugins = bench.open();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    install(&plugins, Channel::Stable);
    // The index has seconds left, and the program stays open beyond that.
    bench.simple(Channel::Stable, 2, "1.1.0", &json!([]));
    let entry = json!([bench.offered.lock().unwrap()["stable"]]);
    // Signing takes its time in a debug build.
    let end = now() + 8;
    bench.index(Channel::Stable, 3, end, &entry);
    plugins.refresh(Channel::Stable).unwrap();
    assert!(only(&plugins).update.is_some() && plugins.offer("test", Channel::Stable, &Progress::default()).is_ok());
    while now() <= end {
        std::thread::sleep(Duration::from_millis(100));
    }
    let refused = |plugins: &Plugins| match plugins.offer("test", Channel::Stable, &Progress::default()) {
        Err(InstallError::Fetch(FetchError::Expired)) => {}
        other => panic!("{:?}", other.err().map(|error| error.to_string())),
    };
    refused(&plugins);
    drop(shows(&plugins, "v1.0.0"));
    drop(plugins);
    // The same after a start.
    let plugins = bench.open();
    assert!(matches!(plugins.refresh(Channel::Stable), Err(InstallError::Fetch(FetchError::Expired))));
    refused(&plugins);
    assert!(only(&plugins).problem.is_none() && only(&plugins).update.is_none());
    shows(&plugins, "v1.0.0");
}

#[test]
fn an_update_that_asks_for_more_waits_for_consent() {
    let bench = bench();
    let plugins = bench.open();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([{ "name": "game.info" }]));
    install(&plugins, Channel::Stable);
    assert!(only(&plugins).update.is_none());
    let more = json!([{ "name": "game.info" }, { "name": "files.delete", "scope": "game", "paths": ["**"] }]);
    let file = bench.simple(Channel::Stable, 2, "1.1.0", &more);
    plugins.refresh(Channel::Stable).unwrap();
    assert_eq!(only(&plugins).update.unwrap().version.to_string(), "1.1.0");
    let offer = plugins.offer("test", Channel::Stable, &Progress::default()).unwrap();
    assert!(offer.asks());
    let shown: Vec<_> = offer.shown.iter().map(|(shown, new)| (shown.name.as_str(), *new)).collect();
    assert_eq!(shown, [("files.delete", true), ("game.info", false)]);
    // Until then the old one goes on.
    shows(&plugins, "v1.0.0");
    drop(offer);
    // Put in place past the dialog, it doesn't run.
    std::fs::write(bench.package(), file).unwrap();
    let plugins = bench.open();
    assert_eq!(only(&plugins).problem, Some(Problem::NeedsConsent));
    assert!(plugins.page("test", Arc::new(|| {})).is_err());
    plugins.consent("test").unwrap();
    shows(&plugins, "v1.1.0");
    // One that asks for less needs no question.
    bench.simple(Channel::Stable, 3, "1.2.0", &json!([]));
    plugins.refresh(Channel::Stable).unwrap();
    let offer = plugins.offer("test", Channel::Stable, &Progress::default()).unwrap();
    assert!(!offer.asks());
    plugins.install(offer, false).unwrap();
    shows(&plugins, "v1.2.0");
}

#[test]
fn a_beta_of_the_app_keeps_to_the_beta_channel() {
    let mut bench = bench();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    bench.simple(Channel::Beta, 1, "1.1.0-beta.3", &json!([]));
    let plugins = bench.open();
    install(&plugins, Channel::Stable);
    drop(plugins);

    bench.only = Some(Channel::Beta);
    let plugins = bench.open();
    plugins.refresh(Channel::Beta).unwrap();
    assert_eq!(only(&plugins).channel, Channel::Beta);
    assert_eq!(only(&plugins).update.unwrap().version.to_string(), "1.1.0-beta.3");
    install(&plugins, Channel::Beta);
    drop(plugins);

    // The final version goes on with what was chosen before.
    bench.only = None;
    bench.simple(Channel::Stable, 2, "1.1.0", &json!([]));
    let plugins = bench.open();
    plugins.refresh(Channel::Stable).unwrap();
    assert_eq!(only(&plugins).channel, Channel::Stable);
    assert_eq!(only(&plugins).update.unwrap().version.to_string(), "1.1.0");
}

#[test]
fn back_to_stable_is_a_downgrade_the_user_asks_for() {
    let bench = bench();
    let plugins = bench.open();
    bench.simple(Channel::Stable, 1, "1.0.0", &json!([]));
    bench.simple(Channel::Beta, 1, "1.1.0-beta.3", &json!([]));
    install(&plugins, Channel::Stable);
    plugins.refresh(Channel::Beta).unwrap();
    assert!(only(&plugins).update.is_none());
    plugins.set_channel("test", Channel::Beta).unwrap();
    assert_eq!(only(&plugins).update.unwrap().version.to_string(), "1.1.0-beta.3");
    assert_eq!(version(&plugins), "1.0.0");
    install(&plugins, Channel::Beta);
    assert_eq!(version(&plugins), "1.1.0-beta.3");
    plugins.set_channel("test", Channel::Stable).unwrap();
    assert!(only(&plugins).update.is_none());
    let offer = plugins.offer("test", Channel::Stable, &Progress::default()).unwrap();
    assert!(offer.is_downgrade());
    assert!(matches!(plugins.install(offer, false), Err(InstallError::Older)));
    assert_eq!(version(&plugins), "1.1.0-beta.3");
    plugins.install(plugins.offer("test", Channel::Stable, &Progress::default()).unwrap(), true).unwrap();
    assert_eq!(version(&plugins), "1.0.0");
}

#[test]
fn turning_off_and_removing() {
    let bench = bench();
    let plugins = bench.open();
    let script = "var __plugin = { default: () => {
        sct.ui.useEffect(() => void sct.call('storage.set', { key: 'a', value: 1 }), []); return 'on' } };";
    bench.release(Channel::Stable, 1, &manifest("1.0.0", Channel::Stable, &json!([])), &[("main.js", script)]);
    install(&plugins, Channel::Stable);
    let page = plugins.page("test", Arc::new(|| {})).unwrap();
    let store = bench.folder.path().join("plugins/data/test/storage.json");
    let end = Instant::now() + Duration::from_secs(20);
    while !store.exists() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    plugins.set_enabled("test", false).unwrap();
    assert!(matches!(page.state(), State::Stopped(_)));
    assert!(plugins.page("test", Arc::new(|| {})).is_err());
    plugins.set_enabled("test", true).unwrap();
    shows(&plugins, "on");
    plugins.remove("test").unwrap();
    assert!(plugins.list().is_empty());
    assert!(!store.exists() && !bench.package().exists());
}

/// The same plugin with another interface, and its entry in the index.
fn with_api(bench: &Bench, version: &str, api: &str) -> Json {
    let mut manifest = manifest(version, Channel::Stable, &json!([]));
    manifest["api"] = json!(api);
    if api != "1.0" {
        manifest["later"] = json!("unknown");
    }
    bench.release(Channel::Stable, 1, &manifest, &[("main.js", PAGE)]);
    bench.offered.lock().unwrap()["stable"].clone()
}

#[test]
fn an_older_app_gets_the_last_version_it_can_run() {
    let bench = bench();
    let mut later = with_api(&bench, "3.0.0", "99.0");
    later["glasses"] = json!("3d");
    let unreadable = json!({ "id": "test", "version": "4.0.0", "api": "100", "shape": "round" });
    let entries = json!([unreadable, later, with_api(&bench, "1.1.0", "1.0"), with_api(&bench, "1.0.0", "1.0")]);
    bench.index(Channel::Stable, 2, u64::MAX, &entries);
    let plugins = bench.open();
    install(&plugins, Channel::Stable);
    assert_eq!(version(&plugins), "1.1.0");
    let item = only(&plugins);
    assert!(item.update.is_none());
    assert_eq!(item.beyond.unwrap().version.to_string(), "3.0.0");
    assert_eq!(plugins.catalogue(Channel::Stable).unwrap().all().len(), 1);
}

#[test]
fn a_plugin_for_a_newer_app_says_so() {
    let bench = bench();
    with_api(&bench, "1.0.0", "99.0");
    let plugins = bench.open();
    plugins.refresh(Channel::Stable).unwrap();
    let needs = Misfit::AppTooOld("99.0".parse().unwrap());
    assert!(
        matches!(plugins.offer("test", Channel::Stable, &Progress::default()), Err(InstallError::Misfit(misfit)) if misfit == needs)
    );

    // Installed by a newer app that was then replaced with this one.
    with_api(&bench, "1.0.0", "1.0");
    bench.index(Channel::Stable, 3, u64::MAX, &json!([bench.offered.lock().unwrap()["stable"]]));
    install(&plugins, Channel::Stable);
    let mut newer = manifest("2.0.0", Channel::Stable, &json!([]));
    newer["api"] = json!("99.0");
    std::fs::write(bench.package(), signed(&newer, Channel::Stable, &[("main.js", PAGE)])).unwrap();
    assert_eq!(only(&bench.open()).problem, Some(Problem::Misfit(needs)));
}

/// Puts a package where the app's installer does.
fn bundle(bench: &Bench, version: &str, capabilities: &Json) {
    let file = signed(&manifest(version, Channel::Stable, capabilities), Channel::Stable, &[("main.js", PAGE)]);
    std::fs::create_dir_all(bench.folder.path().join("app")).unwrap();
    std::fs::write(bench.folder.path().join("app/test.sctplug"), file).unwrap();
}

#[test]
fn what_comes_with_the_app_is_there_and_can_be_updated() {
    let bench = bench();
    let clipboard = json!([{ "name": "clipboard.write" }]);
    bundle(&bench, "1.0.0", &clipboard);
    let plugins = bench.open();
    let item = only(&plugins);
    assert!(item.preinstalled && item.enabled && item.problem.is_none());
    assert!(!bench.package().exists());
    shows(&plugins, "v1.0.0");

    // Nothing new to agree to, although nobody was asked before.
    bench.simple(Channel::Stable, 1, "1.1.0", &clipboard);
    plugins.refresh(Channel::Stable).unwrap();
    let offer = plugins.offer("test", Channel::Stable, &Progress::default()).unwrap();
    assert!(!offer.asks());
    plugins.install(offer, false).unwrap();
    assert_eq!(version(&bench.open()), "1.1.0");

    // A newer app brings a newer one, with what it needs.
    bundle(&bench, "1.2.0", &json!([{ "name": "clipboard.write" }, { "name": "notify.show" }]));
    let plugins = bench.open();
    assert_eq!((version(&plugins), only(&plugins).problem), ("1.2.0".into(), None));
}

#[test]
fn a_broken_update_leaves_what_came_with_the_app() {
    let bench = bench();
    bundle(&bench, "1.0.0", &json!([]));
    bench.simple(Channel::Stable, 1, "1.1.0", &json!([]));
    install(&bench.open(), Channel::Stable);
    std::fs::write(bench.package(), "cut short").unwrap();
    assert_eq!(version(&bench.open()), "1.0.0");
}

#[test]
fn what_came_with_the_app_stays_removed() {
    let bench = bench();
    bundle(&bench, "1.0.0", &json!([]));
    let plugins = bench.open();
    plugins.set_pinned("test", true).unwrap();
    plugins.remove("test").unwrap();
    bundle(&bench, "1.1.0", &json!([]));
    let plugins = bench.open();
    // Its place stays, where the app offers to put it back.
    assert!(plugins.list().is_empty());
    assert_eq!((plugins.removed().len(), plugins.pins()), (1, vec!["test".into()]));
    plugins.restore("test").unwrap();
    assert_eq!((version(&plugins), plugins.pins()), ("1.1.0".into(), vec!["test".into()]));
    assert!(plugins.removed().is_empty());
}

#[test]
fn a_changed_package_of_the_app_is_not_loaded() {
    let bench = bench();
    bundle(&bench, "1.0.0", &json!([]));
    let path = bench.folder.path().join("app/test.sctplug");
    let mut file = std::fs::read(&path).unwrap();
    *file.last_mut().unwrap() ^= 1;
    std::fs::write(&path, file).unwrap();
    assert!(bench.open().list().is_empty());
}

#[test]
fn pins_keep_their_order() {
    let bench = bench();
    bundle(&bench, "1.0.0", &json!([]));
    let plugins = bench.open();
    plugins.set_pins(vec!["test".into(), "gone".into(), "test".into()]).unwrap();
    assert_eq!(bench.open().pins(), ["test"]);
    plugins.set_pinned("test", false).unwrap();
    assert!(plugins.pins().is_empty());
}

#[test]
fn what_belongs_in_the_navigation_is_there_until_it_is_taken_out() {
    let bench = bench();
    let mut manifest = manifest("1.0.0", Channel::Stable, &json!([]));
    manifest["places"] = json!(["tabs"]);
    let file = signed(&manifest, Channel::Stable, &[("main.js", PAGE)]);
    std::fs::create_dir_all(bench.folder.path().join("app")).unwrap();
    std::fs::write(bench.folder.path().join("app/test.sctplug"), file).unwrap();
    let plugins = bench.open();
    assert_eq!(plugins.pins(), ["test"]);
    plugins.set_pinned("test", false).unwrap();
    let plugins = bench.open();
    assert!(plugins.pins().is_empty());
    plugins.remove("test").unwrap();
    plugins.restore("test").unwrap();
    assert_eq!(plugins.pins(), ["test"]);
}

/// Writes a plugin in development where the app looks for them.
fn develop(bench: &Bench, folder: &str, version: &str, capabilities: &Json) {
    let folder = bench.folder.path().join("plugins/dev").join(folder);
    std::fs::create_dir_all(&folder).unwrap();
    let manifest = manifest(version, Channel::Stable, capabilities);
    std::fs::write(folder.join("manifest.json"), manifest.to_string()).unwrap();
    std::fs::write(folder.join("main.js"), PAGE).unwrap();
}

#[test]
fn unsigned_folders_only_in_developer_mode() {
    let bench = bench();
    develop(&bench, "test", "1.0.0", &json!([]));
    let plugins = bench.open();
    assert!(plugins.list().is_empty());
    plugins.set_developer(true).unwrap();
    // It says stable of itself, and is shown as what it is.
    assert_eq!(only(&plugins).channel, Channel::Dev);
    shows(&plugins, "v1.0.0");
    develop(&bench, "test", "1.0.1", &json!([]));
    shows(&plugins, "v1.0.0");
    assert_eq!(plugins.refresh_dev().unwrap(), ["test"]);
    shows(&plugins, "v1.0.1");
    // Also after a start of the app.
    shows(&bench.open(), "v1.0.1");
    assert!(plugins.remove("test").is_err());
    plugins.set_developer(false).unwrap();
    assert!(plugins.list().is_empty());
    assert!(plugins.page("test", Arc::new(|| {})).is_err());
    assert!(bench.folder.path().join("plugins/dev/test/main.js").exists());
}

#[test]
fn one_in_development_is_agreed_to_as_well() {
    let bench = bench();
    let plugins = bench.open();
    plugins.set_developer(true).unwrap();
    assert!(plugins.dev_folder().is_dir());
    develop(&bench, "test", "1.0.0", &json!([{ "name": "clipboard.write" }]));
    plugins.refresh_dev().unwrap();
    assert_eq!(only(&plugins).problem, Some(Problem::NeedsConsent));
    plugins.consent("test").unwrap();
    plugins.refresh_dev().unwrap();
    assert_eq!(only(&plugins).problem, None);
    develop(&bench, "test", "1.0.0", &json!([{ "name": "clipboard.write" }, { "name": "notify.show" }]));
    plugins.refresh_dev().unwrap();
    assert_eq!(only(&plugins).problem, Some(Problem::NeedsConsent));
}

#[test]
fn one_in_development_stands_in_for_the_installed_one() {
    let bench = bench();
    bench.simple(Channel::Stable, 1, "2.0.0", &json!([]));
    let plugins = bench.open();
    install(&plugins, Channel::Stable);
    let session = plugins.page("test", Arc::new(|| {})).unwrap();
    develop(&bench, "mine", "1.0.0", &json!([{ "name": "clipboard.write" }]));
    plugins.set_developer(true).unwrap();
    assert!(!matches!(session.state(), State::Starting | State::Running));
    // What was agreed to for the one isn't for the other.
    assert_eq!((version(&plugins), only(&plugins).problem), ("1.0.0".into(), Some(Problem::NeedsConsent)));
    std::fs::remove_dir_all(plugins.dev_folder().join("mine")).unwrap();
    plugins.refresh_dev().unwrap();
    assert_eq!((version(&plugins), only(&plugins).problem), ("2.0.0".into(), None));
}

#[test]
fn a_folder_that_is_no_plugin_says_why() {
    let bench = bench();
    std::fs::create_dir_all(bench.folder.path().join("plugins/dev/Half done")).unwrap();
    let plugins = bench.open();
    plugins.set_developer(true).unwrap();
    let item = only(&plugins);
    assert_eq!(item.id, "Half done");
    assert!(matches!(item.problem, Some(Problem::Broken(_))));
}

fn with_worker(bench: &Bench, triggers: &Json, worker: &str) -> Plugins {
    let mut manifest = manifest("1.0.0", Channel::Stable, &json!([]));
    manifest["workers"] =
        json!([{ "id": "watch", "main": "watch.js", "name": { "en": "Watch" }, "triggers": triggers }]);
    let page = "var __plugin = { default: () => { const [got, set] = sct.ui.useState([]);
        sct.ui.useEffect(() => sct.listen('message', (batch) => set((got) => [...got, ...batch.map((each) => each.message)])), []);
        return 'got ' + got.join(' ') } };";
    let worker = format!("var __plugin = {{ default: {worker} }};");
    bench.release(Channel::Stable, 1, &manifest, &[("main.js", page), ("watch.js", &worker)]);
    let plugins = bench.open();
    install(&plugins, Channel::Stable);
    plugins
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// Looks at the workers at this time until none runs.
fn settle(plugins: &Plugins, time: u64) {
    let end = Instant::now() + Duration::from_secs(30);
    plugins.tick_at(time);
    while only(plugins).workers[0].1 == WorkerState::Running {
        assert!(Instant::now() < end, "still running");
        std::thread::sleep(Duration::from_millis(5));
        plugins.tick_at(time);
    }
}

#[test]
fn workers_run_on_time_and_tell_the_page() {
    let bench = bench();
    let triggers = json!([{ "type": "interval", "minutes": 10 }, { "type": "event", "name": "game-log-changed" }]);
    let count = "async (trigger) => { const n = (await sct.call('storage.get', { key: 'n' }) ?? 0) + 1;
        await sct.call('storage.set', { key: 'n', value: n }); await sct.call('plugin.post', { to: 'page', message: sct.info.worker + ':' + trigger.type + n }) }";
    let plugins = with_worker(&bench, &triggers, count);
    let start = now();
    settle(&plugins, start);
    // Not again before its time.
    settle(&plugins, start + 300);
    settle(&plugins, start + 601);
    // Many events are one run, and it rests after each.
    for _ in 0..50 {
        plugins.event(EventName::GameLogChanged);
    }
    plugins.event(EventName::InstallChanged);
    settle(&plugins, start + 610);
    settle(&plugins, start + 640);
    settle(&plugins, start + 680);
    let page = shows(&plugins, "got watch:interval1 watch:interval2 watch:event3");
    assert!(!page.page().unwrap().outline().contains('4'));
}

#[test]
fn the_games_log_starts_a_worker_when_it_grows() {
    let mut bench = bench();
    bench.app = Arc::new(FakeApp { game: Some(bench.folder.path().join("LIVE")), ..FakeApp::default() });
    std::fs::create_dir(bench.folder.path().join("LIVE")).unwrap();
    let triggers = json!([{ "type": "event", "name": "game-log-changed" }]);
    let plugins = with_worker(&bench, &triggers, "() => sct.call('plugin.post', { to: 'page', message: 'log' })");
    let log = bench.app.installs()[0].path.join("Game.log");
    std::fs::write(&log, "one\n").unwrap();
    plugins.follow_logs();
    plugins.follow_logs();
    settle(&plugins, now());
    shows(&plugins, "got");
    assert_eq!(only(&plugins).workers[0].1, WorkerState::Waiting);
    std::fs::write(&log, "one\ntwo\n").unwrap();
    plugins.follow_logs();
    settle(&plugins, now() + 60);
    shows(&plugins, "got log");
}

#[test]
fn a_worker_that_fails_is_given_up_until_it_is_asked_for() {
    let bench = bench();
    let script = "(trigger) => { if (trigger.type !== 'manual') throw new Error('broken') }";
    let plugins = with_worker(&bench, &json!([{ "type": "interval", "minutes": 5 }]), script);
    let start = now();
    for round in 0..3 {
        assert_eq!(only(&plugins).workers[0].1, WorkerState::Waiting);
        settle(&plugins, start + round * 400);
    }
    assert_eq!(only(&plugins).workers[0].1, WorkerState::GivenUp);
    plugins.tick_at(start + 5000);
    assert_eq!(only(&plugins).workers[0].1, WorkerState::GivenUp);
    // Off and on again is a new chance.
    plugins.set_enabled("test", false).unwrap();
    plugins.set_enabled("test", true).unwrap();
    assert_eq!(only(&plugins).workers[0].1, WorkerState::Waiting);
}

/// A page that gives a worker what it computes, and says what came back.
fn with_page(bench: &Bench, page: &str, worker: &str) -> Plugins {
    let mut manifest = manifest("1.0.0", Channel::Stable, &json!([]));
    manifest["workers"] = json!([{ "id": "sum", "main": "sum.js", "name": { "en": "Sum" }, "triggers": [] }]);
    let script = |body: &str| format!("var __plugin = {{ default: {body} }};");
    bench.release(Channel::Stable, 1, &manifest, &[("main.js", &script(page)), ("sum.js", &script(worker))]);
    let plugins = bench.open();
    install(&plugins, Channel::Stable);
    plugins
}

#[test]
fn a_page_has_workers_compute_one_after_the_other() {
    let bench = bench();
    let page = "() => { const [got, set] = sct.ui.useState([]);
        sct.ui.useEffect(() => { sct.listen('message', (batch) => set((got) => [...got, ...batch.map((each) => each.message)]));
            for (const to of [10, 100, 1000]) void sct.call('plugin.run', { id: 'sum', data: { to } }) }, []);
        return 'got ' + got.join(' ') }";
    let worker = "async ({ data }) => { let sum = 0; for (let n = 1; n <= data.to; n++) sum += n;
        await sct.call('plugin.post', { to: 'page', message: sum }) }";
    let plugins = with_page(&bench, page, worker);
    // No rest of half a minute between them, and nobody has to look: each starts the next one.
    let began = Instant::now();
    shows(&plugins, "got 55 5050 500500");
    assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
}

/// Whether a small file somewhere in the folder has this text.
fn holds(folder: &Path, text: &str) -> bool {
    std::fs::read_dir(folder).unwrap().flatten().any(|entry| match entry.file_type() {
        Ok(kind) if kind.is_dir() => holds(&entry.path(), text),
        _ => std::fs::read_to_string(entry.path()).is_ok_and(|read| read.contains(text)),
    })
}

#[test]
fn a_closed_page_ends_what_it_has_begun() {
    let bench = bench();
    let page = "() => { sct.ui.useEffect(() => { (async () => {
            for (let n = 0; n < 20; n++) { const end = Date.now() + 50; while (Date.now() < end) {} await sct.call('app.sleep', { ms: 1 }) }
            await sct.call('storage.set', { key: 'done', value: true }) })() }, []); return 'works' }";
    let plugins = with_page(&bench, page, "() => {}");
    let open = shows(&plugins, "works");
    plugins.leave("test", open.clone());
    drop(open);
    assert!(only(&plugins).behind);
    // Opened again it is the same one.
    let again = plugins.page("test", Arc::new(|| {})).unwrap();
    assert!(!only(&plugins).behind && again.page().is_some());
    let id = Arc::downgrade(&again);
    plugins.leave("test", again);
    let began = Instant::now();
    while only(&plugins).behind {
        assert!(began.elapsed() < Duration::from_secs(10), "it stays");
        std::thread::sleep(Duration::from_millis(20));
        plugins.tick();
    }
    assert!(id.upgrade().is_none());
    assert!(holds(bench.folder.path(), "\"done\""), "it was cut off");

    // Then it has nothing to do, and goes at once.
    let idle = with_page(&self::bench(), "() => 'rests'", "() => {}");
    let open = shows(&idle, "rests");
    std::thread::sleep(Duration::from_millis(100));
    idle.leave("test", open);
    assert!(!only(&idle).behind);
}

#[test]
fn a_worker_more_often_than_every_five_minutes_is_refused() {
    let bench = bench();
    let plugins = bench.open();
    let mut fast = manifest("1.0.0", Channel::Stable, &json!([]));
    fast["workers"] = json!([{ "id": "w", "main": "w.js", "name": { "en": "W" }, "triggers": [{ "type": "interval", "minutes": 1 }] }]);
    bench.release(Channel::Stable, 1, &fast, &[("main.js", PAGE), ("w.js", PAGE)]);
    plugins.refresh(Channel::Stable).unwrap();
    assert!(matches!(plugins.offer("test", Channel::Stable, &Progress::default()), Err(InstallError::Package(_))));
    assert!(!Path::new(&bench.package()).exists());
}

#[test]
fn pages_follow_the_language() {
    let bench = bench();
    let script = "var __plugin = { default: () => sct.direction() + ' ' + sct.t('files', { count: 2 }) + ' ' + sct.t('only', {}) };";
    let locales = [
        ("locales/en.json", r#"{"files":{"one":"{count} file","other":"{count} files"},"only":"English"}"#),
        ("locales/zh-CN.json", r#"{"files":{"other":"{count} 个文件"}}"#),
        (
            "locales/ru.json",
            r#"{"files":{"one":"{count} файл","few":"{count} файла","many":"{count} файлов","other":"{count} файла"}}"#,
        ),
    ];
    let files = [&[("main.js", script)], locales.as_slice()].concat();
    bench.release(Channel::Stable, 1, &manifest("1.0.0", Channel::Stable, &json!([])), &files);
    let plugins = bench.open();
    install(&plugins, Channel::Stable);
    let _page = shows(&plugins, "ltr 2 files English");
    for (locale, text) in
        [("zh_TW", "ltr 2 个文件 English"), ("ru", "ltr 2 файла English"), ("ar", "rtl 2 files English")]
    {
        *bench.app.locale.lock().unwrap() = locale.into();
        plugins.language_changed();
        shows(&plugins, text);
    }
}
