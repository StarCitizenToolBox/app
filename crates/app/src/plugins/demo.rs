//! The plugins page with made-up plugins. They go to a folder of their own
//! under the system's for temporary files, where the real store loads them
//! from; their page runs in the real sandbox.

use super::{Ask, Fetched, Leave, Offered, host, server, telemetry, window};
use crate::state::{Main, Tab};
use rune::{Cx, El, TextEdit};
use sctoolbox_plugins::catalogue::{Catalogue, Picture, Release};
use sctoolbox_plugins::download::Progress;
use sctoolbox_plugins::manifest::{Api, Declared, EventName, Misfit, Source};
use sctoolbox_plugins::server::Network;
use sctoolbox_plugins::store::{Problem, ServerItem, ServerSaved};
use sctoolbox_plugins::{Channel, Plugins as Store};
use sctoolbox_telemetry::Service;
use semver::Version;
use serde_json::{Value as Json, json};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;

const MANIFESTS: &str = include_str!("../../../../demo/plugins/manifests.json");
const GALLERY: &str = include_str!("../../../../demo/plugins/gallery.js");

/// One of them has closed source.
const CLOSED: &str = "gallery";

fn manifests() -> Vec<Json> {
    serde_json::from_str(MANIFESTS).expect("demo/plugins/manifests.json is a list of manifests")
}

fn close_source(manifest: &mut Json) {
    (manifest["main"], manifest["source"]) = ("main.wasm".into(), "closed".into());
    manifest["closedReason"] = serde_json::json!({
        "zh-CN": "使用了合作方授权的识别算法，合同不允许公开这部分代码。",
        "zh-TW": "使用了合作方授權的辨識演算法，合約不允許公開這部分程式碼。",
        "en": "It uses a recognition method licensed from a partner, and the contract doesn't allow publishing that code.",
        "ja": "提携先からライセンスされた認識アルゴリズムを使用しており、契約上この部分のコードを公開できません。",
        "ru": "Используется алгоритм распознавания, полученный от партнёра по лицензии: договор не позволяет публиковать этот код.",
    });
}

/// One per thread: tests that run side by side must not share a store.
fn root() -> PathBuf {
    let thread = format!("{:?}", std::thread::current().id()).replace(|sign: char| !sign.is_ascii_digit(), "");
    std::env::temp_dir().join(format!("sctoolbox-demo-{}-{thread}", std::process::id()))
}

/// What earlier runs left behind: a headless run ends without tidying up.
fn clear_old() {
    let hour = std::time::Duration::from_secs(3600);
    for entry in std::fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with("sctoolbox-demo-");
        let age = entry.metadata().and_then(|data| data.modified()).ok().and_then(|time| time.elapsed().ok());
        if ours && age.is_some_and(|age| age > hour) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The plugin's folder, as its build leaves it.
fn folder(root: &std::path::Path, manifest: &Json) -> std::io::Result<PathBuf> {
    let folder = root.join(manifest["id"].as_str().unwrap_or_default());
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("manifest.json"), manifest.to_string())?;
    std::fs::write(folder.join("main.js"), GALLERY)?;
    std::fs::write(folder.join("main.wasm"), "")?;
    Ok(folder)
}

fn store(app: &mut Main, wanted: &[&str]) -> Option<(Store, PathBuf)> {
    clear_old();
    let root = root();
    let telemetry = Service::open(root.join("telemetry.json"));
    let store = host::open(None, app.plugins.told.clone(), app.api.clone(), root.join("state"), None, telemetry, None);
    let wanted = |manifest: &&Json| wanted.iter().any(|id| manifest["id"] == *id);
    for manifest in manifests().iter().filter(wanted) {
        folder(&store.dev_folder(), manifest).ok()?;
    }
    store.set_developer(true).ok()?;
    store.list().iter().try_for_each(|item| store.consent(&item.id)).ok()?;
    Some((store, root))
}

fn fill(app: &mut Main, wanted: &[&str]) -> Option<PathBuf> {
    app.tab = Tab::Plugins;
    app.tell_plugins();
    let (store, root) = store(app, wanted)?;
    app.plugins.opened(store);
    app.plugins.developer = false;
    for item in &mut app.plugins.items {
        item.channel = if item.id == "log-analyzer" { Channel::Beta } else { Channel::Stable };
    }
    Some(root)
}

/// The made-up plugins as the repository would list them.
fn releases() -> Vec<Release> {
    let text = |value: &Json| serde_json::from_value(value.clone()).unwrap_or_default();
    let release = |manifest: Json| Release {
        id: manifest["id"].as_str().unwrap_or_default().into(),
        version: Version::new(1, 1, 0),
        name: text(&manifest["name"]),
        description: text(&manifest["description"]),
        author: "StarCitizenToolBox".into(),
        api: Api { major: 1, minor: 0 },
        icon: manifest["icon"].as_str().unwrap_or_default().into(),
        source: if manifest["id"] == CLOSED { Source::Closed } else { Source::Open },
        file: String::new(),
        sha512: String::new(),
        size: 96 << 10,
        capabilities: Vec::<Declared>::new(),
        platforms: Vec::new(),
        icon_file: Picture::default(),
        screenshot: Picture::default(),
    };
    manifests().into_iter().map(release).collect()
}

pub fn list(app: &mut Main) {
    fill(app, &["keybindings", "log-analyzer", "game-repair"]);
    if let Some(item) = app.plugins.items.iter_mut().find(|item| item.id == "keybindings") {
        item.update = releases().into_iter().next();
    }
    if let Some(item) = app.plugins.items.iter_mut().find(|item| item.id == "game-repair") {
        item.problem = Some(Problem::NeedsConsent);
    }
}

/// As [`pinned`], with one turned off and one that came with the app removed.
pub fn off(app: &mut Main) {
    pinned(app);
    if let Some(item) = app.plugins.items.iter_mut().find(|item| item.id == "log-analyzer") {
        (item.enabled, item.beyond) = (false, None);
    }
    take_out(app, "performance");
}

fn take_out(app: &mut Main, id: &str) {
    let Some(place) = app.plugins.items.iter().position(|item| item.id == id) else { return };
    app.plugins.removed.extend(app.plugins.items.remove(place).package);
}

/// What is missing keeps its card.
pub fn home_off(app: &mut Main) {
    home(app);
    take_out(app, "performance");
    if let Some(item) = app.plugins.items.iter_mut().find(|item| item.id == "game-doctor") {
        item.enabled = false;
    }
}

pub fn ask_missing(app: &mut Main) {
    home_off(app);
    app.plugins.dialog = Some(Ask::Missing("performance".into(), window::Way::List));
}

pub fn card_menu(app: &mut Main) {
    pinned(app);
    app.plugins.card_menus.entry("game-doctor".into()).or_default().open();
}

/// As [`list`], with plugins that came with the app and in the navigation.
pub fn pinned(app: &mut Main) {
    fill(app, &["game-doctor", "performance", "keybindings", "log-analyzer"]);
    mark_preinstalled(app);
    app.plugins.pins = ["keybindings", "log-analyzer", "performance"].map(String::from).to_vec();
    if let Some(item) = app.plugins.items.iter_mut().find(|item| item.id == "log-analyzer") {
        item.beyond = releases().into_iter().next();
    }
    if let Some(item) = app.plugins.items.iter_mut().find(|item| item.id == "keybindings") {
        item.problem = Some(Problem::Misfit(Misfit::AppTooOld(Api { major: 1, minor: 2 })));
    }
}

fn mark_preinstalled(app: &mut Main) {
    for item in &mut app.plugins.items {
        item.preinstalled = ["game-doctor", "performance", "keybindings", "log-analyzer"].contains(&&*item.id);
        item.channel = Channel::Stable;
    }
}

pub fn home(app: &mut Main) {
    fill(app, &["game-doctor", "performance"]);
    mark_preinstalled(app);
    app.tab = Tab::Home;
}

/// A full page beside the navigation.
pub fn beside(app: &mut Main) {
    fill(app, &["log-analyzer"]);
    app.plugins.beside = true;
    gallery(app, json!({ "kind": "full" }));
    app.plugins.pins = vec!["gallery".into()];
}

pub fn ask_pin(app: &mut Main) {
    list(app);
    app.plugins.dialog = Some(Ask::Pin("log-analyzer".into(), std::sync::mpsc::channel().0));
}

pub fn ask_telemetry(app: &mut Main) {
    list(app);
    let question = telemetry::Question { plugin: Some("log-analyzer".into()), ..Default::default() };
    app.plugins.dialog = Some(Ask::Telemetry(Box::new(question)));
}

/// Whether the plugin's phones may trigger actions.
pub fn ask_phone_actions(app: &mut Main) {
    serving(app);
    let acts = json!({ "name": "telemetry.act", "actions": ["v_deploy_landing_system", "v_lights", "v_power_toggle"] });
    let item = app.plugins.items.iter_mut().find(|item| item.id == "log-analyzer");
    if let (Some(package), Ok(acts)) = (item.and_then(|item| item.package.as_mut()), serde_json::from_value(acts)) {
        std::sync::Arc::make_mut(package).manifest.capabilities.push(acts);
    }
    app.ask_phone_actions("log-analyzer", None);
}

/// A plugin whose page is open to phones.
pub fn serving(app: &mut Main) {
    list(app);
    let device = |(id, name, last): (&str, &str, u64)| {
        serde_json::from_value(json!({ "id": id, "name": name, "hash": "", "first": last, "last": last })).ok()
    };
    let devices = [("a", "iPhone · Safari", 1_798_700_000), ("b", "Android · Chrome", 1_796_500_000)];
    let saved = ServerSaved {
        address: Some(ADDRESS),
        port: Some(47_816),
        telemetry: true,
        devices: devices.into_iter().filter_map(device).collect(),
        ..Default::default()
    };
    let server = ServerItem {
        on: Some(format!("http://{ADDRESS}:47816")),
        clients: 2,
        saved,
        reads_telemetry: true,
        acts: true,
        certificate: Some("3F A2 91 0C 7B 55 E8 D4".into()),
        ..Default::default()
    };
    if let Some(item) = app.plugins.items.iter_mut().find(|item| item.id == "log-analyzer") {
        item.server = Some(server);
    }
}

const ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5));

pub fn ask_server(app: &mut Main) {
    serving(app);
    let networks = vec![Network { address: ADDRESS, name: "Wi-Fi".into() }];
    let (address, port) = (Some(ADDRESS), TextEdit::new("47816"));
    let start = Box::new(server::Start { networks, address, port, ..Default::default() });
    app.plugins.dialog = Some(Ask::Server("log-analyzer".into(), server::Open::Start(start)));
}

pub fn server_settings(app: &mut Main) {
    serving(app);
    app.plugins.dialog = Some(Ask::Server("log-analyzer".into(), server::Open::Settings));
}

pub fn catalogue(app: &mut Main) {
    fill(app, &["keybindings"]);
    let catalogue = Catalogue { serial: 1, plugins: releases(), ..Default::default() };
    app.plugins.catalogues.insert(Channel::Stable, Fetched::Ready(Arc::new(catalogue)));
    app.tab = Tab::Catalogue;
}

/// Large ones on their way: one in the middle, one just begun, one that is being
/// checked.
pub fn fetching(app: &mut Main) {
    let sizes = [("log-analyzer", 96 << 20), ("gallery", 41 << 20), ("performance", 7 << 20)];
    if let Some(Fetched::Ready(catalogue)) = app.plugins.catalogues.get_mut(&Channel::Stable) {
        let releases = Arc::make_mut(catalogue).plugins.iter_mut();
        for release in releases {
            let size = sizes.iter().find(|(id, _)| *id == release.id);
            release.size = size.map_or(release.size, |(_, size)| *size);
        }
    }
    for ((id, size), share) in sizes.into_iter().zip([0.58, 0.07, 1.0]) {
        let progress = Progress::default();
        progress.set((size as f64 * share) as u64, size);
        app.plugins.busy.insert(id.into(), Arc::new(progress));
    }
}

/// The same from the guide.
pub fn fetching_several(app: &mut Main) {
    fetching(app);
    let (progress, size) = (Progress::default(), 24 << 20);
    progress.set(size / 3, size);
    app.plugins.busy.insert("keybindings".into(), Arc::new(progress));
    for item in &mut app.plugins.items {
        item.update.iter_mut().for_each(|update| update.size = size);
    }
    super::choose::demo_works(app);
}

/// Some here, more to be had, and one with an update.
pub fn list_to_choose(app: &mut Main) {
    fill(app, &["keybindings", "performance", "p4k-viewer"]);
    for item in &mut app.plugins.items {
        item.preinstalled = item.id != "keybindings";
        item.update = releases().into_iter().find(|release| release.id == item.id && item.id == "keybindings");
    }
    let catalogue = Catalogue { serial: 1, plugins: releases(), ..Default::default() };
    app.plugins.catalogues.insert(Channel::Stable, Fetched::Ready(Arc::new(catalogue)));
}

pub fn offline(app: &mut Main) {
    fill(app, &[]);
    let why = super::explain(&super::InstallError::Fetch(super::FetchError::Offline(String::new())));
    app.plugins.catalogues.insert(Channel::Stable, Fetched::Failed(why));
    app.tab = Tab::Catalogue;
}

/// What a plugin may do, before it is installed.
pub fn install(app: &mut Main) {
    ask_install(app, |manifest| manifest["commit"] = "0a1b2c3".into());
}

/// The same for one nobody can review.
pub fn install_closed(app: &mut Main) {
    ask_install(app, close_source);
}

fn ask_install(app: &mut Main, change: fn(&mut Json)) {
    let Some(root) = fill(app, &["log-analyzer"]) else { return };
    let Some(store) = app.plugins.store.clone() else { return };
    let mut manifest = manifests().swap_remove(0);
    change(&mut manifest);
    if let Ok(offer) = folder(&root, &manifest).map_err(Into::into).and_then(|folder| store.preview(&folder)) {
        app.plugins.offers.push_back(Offered::One(Box::new(offer), false));
    }
}

/// The full page is about to close, with changes in it.
pub fn unsaved(app: &mut Main) {
    let id = app.plugins.full.clone().unwrap_or_default();
    app.plugins.unsaved.push_back((id, Leave::Close(None)));
}

/// Three at once, one of them closed, over whatever page there is.
pub fn ask_several(app: &mut Main) {
    let Some(store) = app.plugins.store.clone() else { return };
    let root = root().join("offers");
    let offer = |mut manifest: Json| {
        if manifest["id"] == "game-repair" {
            close_source(&mut manifest);
        }
        store.preview(&folder(&root, &manifest).ok()?).ok()
    };
    let wanted = ["keybindings", "log-analyzer", "game-repair"];
    let chosen = manifests().into_iter().filter(|manifest| wanted.iter().any(|id| manifest["id"] == *id));
    app.plugins.offers.push_back(Offered::Several(chosen.filter_map(offer).collect(), false));
}

pub fn settings_closed(app: &mut Main) {
    fill(app, &[]);
    let Some(store) = app.plugins.store.clone() else { return };
    let mut manifest = manifests().swap_remove(0);
    close_source(&mut manifest);
    let added = folder(&store.dev_folder(), &manifest).and_then(|_| store.refresh_dev());
    if added.and_then(|_| store.consent("keybindings")).is_ok() {
        app.plugins.reload();
        app.plugins.dialog = Some(Ask::Settings("keybindings".into()));
    }
}

pub fn settings(app: &mut Main) {
    list(app);
    app.plugins.dialog = Some(Ask::Settings("log-analyzer".into()));
}

/// The same page in each of the forms.
fn gallery(app: &mut Main, view: Json) {
    fill(app, &[]);
    let Some(store) = app.plugins.store.clone() else { return };
    let Some(mut manifest) = manifests().into_iter().find(|manifest| manifest["id"] == "gallery") else { return };
    manifest["view"] = view;
    let added = folder(&store.dev_folder(), &manifest).and_then(|_| store.refresh_dev());
    if added.and_then(|_| store.consent("gallery")).is_ok() {
        app.plugins.reload();
        window::show_now(app, "gallery");
    }
}

pub fn in_window(app: &mut Main) {
    gallery(app, json!({ "kind": "window" }));
}

pub fn in_dialog(app: &mut Main) {
    gallery(app, json!({ "kind": "dialog", "width": 900 }));
}

pub fn in_full(app: &mut Main) {
    gallery(app, json!({ "kind": "full" }));
}

/// A plugin's window in place of the main one, where a scene opened it: a
/// picture is of one window.
pub fn view(app: &Main, cx: &mut Cx<Main>) -> El {
    match &app.plugins.shown {
        Some(id) => window::window(app, id, cx),
        None => crate::shell::view(app, cx),
    }
}

fn copy(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// A built plugin from `SCTOOLBOX_PLUGIN=<folder>` with the real modules, on
/// the installation in `SCTOOLBOX_GAME`.
pub fn folder_page(app: &mut Main) {
    let Some(folder) = std::env::var_os("SCTOOLBOX_PLUGIN").map(PathBuf::from) else { return };
    if let Ok(game) = std::env::var("SCTOOLBOX_GAME") {
        app.installs = vec![game.clone()];
        app.install = game;
    }
    fill(app, &[]);
    let Some(store) = app.plugins.store.clone() else { return };
    let added = copy(&folder, &store.dev_folder().join("shown")).and_then(|()| store.refresh_dev());
    match added.map(|ids| ids.into_iter().next().unwrap_or_default()).and_then(|id| store.consent(&id).map(|()| id)) {
        Ok(id) => {
            app.plugins.reload();
            store.event(EventName::InstallChanged);
            window::show_now(app, &id);
        }
        Err(error) => app.notice = Some(error.to_string()),
    }
}
