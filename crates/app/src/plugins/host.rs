//! What the app tells plugins about itself, and what it does for them.

use crate::edition;
use crate::plugins::hosts::Hosts;
use crate::plugins::localization::{Library, Localization};
use crate::plugins::{Ask, Plugins, Store, overlay, sense};
use crate::state::{Handle, Main, connect};
use rune::{ClipboardContent, ClipboardImage, CopyError, FileDialogOptions, FileDialogResult, Tx};
use sctoolbox_core::api::Api;
use sctoolbox_core::keybinding::{Aliases, Repository};
use sctoolbox_core::localization::{Language, Version};
use sctoolbox_core::p4k::png;
use sctoolbox_core::usage::{Counter, Outcome};
use sctoolbox_core::wine::{Place, Start};
use sctoolbox_core::{install, launcher, settings};
use sctoolbox_elevate::hosts::HostEntry;
use sctoolbox_elevate::{Elevator, Error, FileChange, Operation, Run};
use sctoolbox_keybindings::{Input, Keybindings, capture};
use sctoolbox_p4k::P4k;
use sctoolbox_plugins::catalogue::BASE;
use sctoolbox_plugins::manifest::EventName;
use sctoolbox_plugins::native::{Web, mark_anti_cheat};
use sctoolbox_plugins::pictures::Raster;
use sctoolbox_plugins::places::{App, Chord, Elevate, Install, Pick, Pressed};
use sctoolbox_plugins::server::PairingTexts;
use sctoolbox_plugins::signing::Keys;
use sctoolbox_plugins::store::Config;
use sctoolbox_plugins::{Channel, ErrorKind, HostError, Text};
use sctoolbox_telemetry::{Service, Telemetry};
use sctoolbox_ui::i18n;
use serde::Deserialize;
use serde_json::Value as Json;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// What plugins may ask at any time, from any thread.
#[derive(Clone, Default)]
pub struct Told {
    language: String,
    /// The chosen one first.
    installs: Vec<PathBuf>,
    /// Where the user says the RSI Launcher is.
    launcher: Option<PathBuf>,
    place: Place,
    wine: settings::Wine,
    internal_dns: bool,
    usage: Counter,
}

pub struct Host {
    /// `None` in pictures.
    handle: Option<Handle>,
    told: Arc<Mutex<Told>>,
    /// The app's folder for plugins.
    folder: PathBuf,
    /// The app's own, once it asked a server something.
    api: Arc<OnceLock<Api>>,
    sounds: sense::Sounds,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Main {
    /// Once, when the program starts for real: plugins with background tasks
    /// run without their page.
    pub fn start_plugins(&mut self, surface: overlay::Surface) {
        let (Some(handle), Some(folder)) = (self.handle.clone(), settings::folder()) else { return };
        let (told, api) = (self.plugins.told.clone(), self.api.clone());
        let telemetry = Service::open(folder.join("telemetry.json"));
        super::telemetry::follow(self, &telemetry);
        self.plugins.telemetry = Some(telemetry.clone());
        let only = edition::only_channel();
        (self.plugins.only, self.plugins.channel) = (only, only.unwrap_or_default());
        // Every package is read and its signatures are checked.
        self.run(
            move || open(Some(handle), told, api, folder.join("plugins"), bundled(), telemetry, only),
            |app, store, tx| {
                store.run_workers();
                overlay::follow(surface, store.clone());
                app.plugins.opened(store);
                app.load_covers(tx);
                app.refresh_catalogues();
            },
        );
    }

    /// Passes on what changed since the last view.
    pub fn tell_plugins(&self) {
        // Only what is in front hears the user.
        let front = self.plugin_in_front();
        for id in self.plugins.full.iter().chain(&self.plugins.over) {
            if let Some(open) = self.plugins.open.get(id) {
                open.session.focus(!self.plugins.away && front == Some(id));
                open.session.front(self.plugin_is_shown(id));
            }
        }
        let Plugins { told, store, .. } = &self.plugins;
        let chosen = self.installs.iter().filter(|path| **path == self.install);
        let others = self.installs.iter().filter(|path| **path != self.install);
        let installs: Vec<PathBuf> = chosen.chain(others).map(PathBuf::from).collect();
        let (language, moved) = {
            let mut told = lock(told);
            let place = &self.wine.place;
            let changed = (told.language != i18n::locale().id, told.installs != installs || told.place != *place);
            told.language = i18n::locale().id.to_string();
            told.installs = installs;
            told.launcher = self.config.as_ref().and_then(|config| config.launcher_folder.clone());
            told.place = place.clone();
            told.wine = self.config.as_ref().map(|config| config.wine.clone()).unwrap_or_default();
            told.internal_dns = self.internal_dns();
            told.usage = self.usage.clone();
            changed
        };
        let Some(store) = store.clone().filter(|_| language || moved) else { return };
        self.run(
            move || {
                if language {
                    store.language_changed();
                }
                if moved {
                    store.event(EventName::InstallChanged);
                }
            },
            |_, (), _| (),
        );
    }
}

/// Where the installer puts the plugins that come with the app.
fn bundled() -> Option<PathBuf> {
    if let Some(folder) = std::env::var_os("SCTOOLBOX_BUNDLED").filter(|_| cfg!(debug_assertions)) {
        return Some(folder.into());
    }
    let program = std::env::current_exe().ok()?.canonicalize().ok()?;
    let folder = program.parent()?;
    let places = [folder.join("plugins"), folder.join("../share/sctoolbox/plugins")];
    places.into_iter().find(|place| place.is_dir())
}

pub fn open(
    handle: Option<Handle>,
    told: Arc<Mutex<Told>>,
    api: Arc<OnceLock<Api>>,
    folder: PathBuf,
    bundled: Option<PathBuf>,
    telemetry: Service,
    only: Option<Channel>,
) -> Store {
    sctoolbox_plugins::fonts::drawn_by(|font| _ = rune::text::add_static_font(font));
    let host =
        Arc::new(Host { handle: handle.clone(), told, folder: folder.clone(), api, sounds: sense::Sounds::default() });
    let (bindings, library, archives, shown) = (host.clone(), host.clone(), host.clone(), host.clone());
    let (desk, counted) = (host.clone(), host.clone());
    Store::open(Config {
        folder,
        bundled,
        app: host.clone(),
        http: Arc::new(Web::default()),
        elevate: host,
        keys: Keys::built_in(),
        base: BASE.into(),
        only,
        extend: Box::new(move |modules| {
            let hardware = Arc::new(capture::System);
            modules
                .with(Keybindings::new(bindings, hardware.clone()))
                .with(Input::new(hardware))
                .with(Localization::new(library))
                .with(P4k::new(archives))
                .with(Telemetry::new(telemetry, desk))
                .with(Hosts(shown))
                .watched(Arc::new(move |plugin, op, error| counted.count(plugin, op, error)))
        }),
        changed: Arc::new(move || {
            if let Some(handle) = &handle {
                handle.update(|app, tx| {
                    app.plugins.reload();
                    app.load_covers(tx);
                });
                overlay::poke();
            }
        }),
    })
}

impl Host {
    /// What v3 counted and plugins do now, under the same names.
    fn count(&self, plugin: &str, op: &str, error: Option<&HostError>) {
        let key = match (plugin, op) {
            ("performance", "files.writeText") => "performance_apply",
            ("hosts-booster", "elevate.run") => "host_dns_boost",
            ("p4k-viewer", "p4k.open") => "unp4k_launch",
            _ => return,
        };
        let outcome = match error.map(|error| error.kind) {
            None => Outcome::Success,
            Some(ErrorKind::Cancelled) => Outcome::Cancelled,
            Some(ErrorKind::Denied) => Outcome::Failure("permission"),
            Some(ErrorKind::Missing) => Outcome::Failure("not_found"),
            Some(_) => Outcome::Failure("unknown"),
        };
        let usage = lock(&self.told).usage.clone();
        usage.count(key, Outcome::Begun, None);
        usage.count(key, outcome, None);
    }

    fn api(&self) -> &Api {
        let internal_dns = lock(&self.told).internal_dns;
        connect(&self.api, internal_dns)
    }

    /// The app's own downloads, which the settings can clear.
    fn translations(&self) -> PathBuf {
        self.folder.with_file_name("localization")
    }

    fn game(&self) -> Option<PathBuf> {
        lock(&self.told).installs.first().cloned()
    }

    fn place(&self) -> Place {
        lock(&self.told).place.clone()
    }

    pub(super) fn do_later(&self, work: impl FnOnce(&mut Main, &mut Tx) + Send + 'static) {
        if let Some(handle) = &self.handle {
            handle.update(work);
        }
    }

    /// Under Wine, which needs no administrator.
    fn start_launcher(&self, place: &Place, folder: Option<&Path>, affinity: Option<u64>) -> Result<(), HostError> {
        let set = lock(&self.told).wine.clone();
        let start = Start::find(&set, place.prefix.as_deref(), folder);
        let start = start.ok_or_else(|| HostError::new(ErrorKind::Missing, "no way to start the RSI Launcher"))?;
        launcher::close();
        start.run(affinity).map_err(|error| HostError::new(ErrorKind::Failed, format!("{}: {error}", start.text())))
    }

    fn aliases_file(&self) -> PathBuf {
        self.folder.join("sticks.json")
    }
}

impl App for Host {
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }

    fn language(&self) -> String {
        lock(&self.told).language.clone()
    }

    fn installs(&self) -> Vec<Install> {
        let install = |path: &PathBuf| {
            let channel = path.file_name()?.to_str()?.to_string();
            Some(Install { path: path.clone(), channel })
        };
        lock(&self.told).installs.iter().filter_map(install).collect()
    }

    fn missing_installs(&self) -> Vec<PathBuf> {
        let place = self.place();
        let log = place.log().and_then(|path| std::fs::read(path).ok()).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        install::missing_games(&log, place.prefix.as_deref(), &install::channels()).unwrap_or_default()
    }

    fn launcher_folder(&self) -> Option<PathBuf> {
        self.place().app_data("Roaming/rsilauncher")
    }

    fn shader_folder(&self) -> Option<PathBuf> {
        self.place().app_data("Local/Star Citizen")
    }

    fn toast(&self, plugin: &str, message: &str, tone: &str) {
        let (plugin, message, tone) = (plugin.to_string(), message.to_string(), tone.to_string());
        self.do_later(move |app, _| app.plugin_toast(&plugin, message, tone));
    }

    fn notify(&self, plugin: &str, title: &str, body: &str) {
        if crate::notify::show(&format!("plugin-{plugin}"), title, body) {
            return;
        }
        // Without messages of the system: the app's own line.
        let notice = [title, body].iter().filter(|text| !text.is_empty()).copied().collect::<Vec<_>>().join("\n");
        self.do_later(move |app, _| app.notice = Some(notice));
    }

    fn copy(&self, text: &str) {
        let text = text.to_string();
        self.do_later(move |_, tx| tx.copy(text));
    }

    fn copy_image(&self, image: &Raster) -> Result<(), HostError> {
        let fail = |reason: String| HostError::new(ErrorKind::Failed, reason);
        let png = png(image.width, image.height, &image.rgba).map_err(|error| fail(error.to_string()))?;
        let image = ClipboardImage::from_png(png).ok_or_else(|| fail("the picture is too large".into()))?;
        let (sender, answer) = channel();
        self.do_later(move |_, tx| {
            let done = move |_: &mut Main, copied: Result<(), CopyError>, _: &mut Tx| drop(sender.send(copied));
            tx.copy_rich_then(ClipboardContent::new("").with_image(image), done);
        });
        // When the window is gone nobody answers.
        match answer.recv() {
            Ok(Err(error)) => Err(fail(error.to_string())),
            _ => Ok(()),
        }
    }

    fn open_url(&self, url: &str) {
        let url = url.to_string();
        self.do_later(move |_, tx| {
            if let Err(error) = tx.open_url(&url) {
                tracing::warn!(%error, "a plugin's link not opened");
            }
        });
    }

    fn reveal(&self, path: PathBuf) {
        self.do_later(move |_, tx| {
            if let Err(error) = tx.reveal_path(&path) {
                tracing::warn!(%error, "a plugin's path not shown");
            }
        });
    }

    fn pick(&self, what: Pick) -> Option<PathBuf> {
        let (sender, answer) = channel();
        self.do_later(move |_, tx| {
            // When the window is gone nobody waits.
            let done = move |_: &mut Main, answer: FileDialogResult, _: &mut Tx| drop(sender.send(answer));
            let options = FileDialogOptions::default();
            match what {
                Pick::File { title, extensions } => {
                    let options = FileDialogOptions { title, filters: filters(extensions), ..options };
                    tx.open_file(options, done);
                }
                Pick::Folder { title } => {
                    tx.open_folder(FileDialogOptions { title, ..options }, done);
                }
                Pick::Save { title, name } => {
                    let options = FileDialogOptions { title, file_name: Some(name), ..options };
                    tx.save_file(options, done);
                }
            }
        });
        answer.recv().ok()?.ok()?
    }

    fn play_sound(&self, plugin: &str, sound: &[u8], volume: f32) -> Result<(), HostError> {
        self.sounds.play(plugin, sound, volume)
    }

    fn stop_sound(&self, plugin: &str) {
        self.sounds.stop(plugin);
    }

    fn hotkey(&self, plugin: &str, keys: &Chord, pressed: Pressed) -> Result<Box<dyn Any + Send>, HostError> {
        sense::hotkey(self.handle.as_ref(), plugin, keys, pressed)
    }

    fn ask_pin(&self, plugin: &str) -> bool {
        let (sender, answer) = channel();
        let id = plugin.to_string();
        self.do_later(move |app, _| app.plugins.dialog = Some(Ask::Pin(id, sender)));
        answer.recv().unwrap_or(false)
    }

    fn ask_server(&self, plugin: &str) {
        self.ask_to_serve(plugin);
    }

    fn ask_phone_actions(&self, plugin: &str) {
        self.ask_phone_actions(plugin);
    }

    fn show_pairing(&self, plugin: &str) {
        let plugin = plugin.to_string();
        self.do_later(move |app, _| app.pair(&plugin));
    }

    fn pairing_texts(&self) -> PairingTexts {
        Self::words_for_pairing(lock(&self.told).language.clone())
    }
}

fn filters(extensions: Vec<String>) -> Vec<(String, Vec<String>)> {
    if extensions.is_empty() {
        return Vec::new();
    }
    let name = extensions.iter().map(|extension| format!("*.{extension}")).collect::<Vec<_>>().join(" ");
    vec![(name, extensions)]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entries {
    entries: Vec<HostEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Switched {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Launch {
    /// Processors that are not for the launcher and the game it starts, by the
    /// `id` they have in `system.info`.
    #[serde(default)]
    without: Vec<u32>,
}

/// A mask of the processors left, or `None` for all of them.
fn affinity(processors: u32, without: &[u32]) -> Result<Option<u64>, HostError> {
    if without.is_empty() {
        return Ok(None);
    }
    if !(1..=64).contains(&processors) {
        return Err(HostError::invalid("processors can only be left out of up to 64"));
    }
    let all = u64::MAX >> (64 - processors);
    let left = without.iter().filter(|id| **id < 64).fold(all, |left, id| left & !(1 << id));
    if left == 0 {
        return Err(HostError::invalid("no processor would be left"));
    }
    Ok((left != all).then_some(left))
}

/// What of `sctoolbox-elevate` plugins may ask for. Paths are the app's, never
/// the plugin's.
impl Elevate for Host {
    fn operations(&self) -> Vec<(&'static str, Text)> {
        vec![
            ("set-hosts", Text::new("elevate_set_hosts")),
            ("set-nvme-sector-size", Text::new("elevate_nvme")),
            ("install-anti-cheat", Text::new("elevate_anti_cheat")),
            ("launch-rsi-launcher", Text::new("elevate_launcher")),
        ]
    }

    fn run(&self, operation: &str, args: &Json) -> Result<Json, HostError> {
        fn read<T: serde::de::DeserializeOwned>(args: &Json) -> Result<T, HostError> {
            T::deserialize(args).map_err(|error| HostError::invalid(error.to_string()))
        }
        let anti_cheat = (operation == "install-anti-cheat").then(|| self.game()).flatten();
        let mut elevator = Elevator::default();
        let operation = match operation {
            "set-hosts" => Operation::SetHosts { entries: read::<Entries>(args)?.entries },
            "set-nvme-sector-size" => Operation::SetNvmeSectorSize { enabled: read::<Switched>(args)?.enabled },
            "install-anti-cheat" => {
                let gone = || HostError::new(ErrorKind::Missing, "no installation is chosen");
                Operation::InstallAntiCheat { game: anti_cheat.clone().ok_or_else(gone)? }
            }
            "launch-rsi-launcher" => {
                let without = read::<Launch>(args)?.without;
                let processors = std::thread::available_parallelism().map_or(0, |number| number.get() as u32);
                let affinity = affinity(processors, &without)?;
                let chosen = lock(&self.told).launcher.clone();
                let (place, game) = (self.place(), self.game());
                let folder = launcher::find(chosen.as_deref(), game.as_deref(), place.prefix.as_deref());
                if cfg!(not(windows)) {
                    return self.start_launcher(&place, folder.as_deref(), affinity).map(|()| Json::Null);
                }
                let folder = folder.ok_or_else(|| HostError::new(ErrorKind::Missing, "no RSI Launcher found"))?;
                // Without the user's yes they keep the one that runs.
                elevator = elevator.when_allowed(launcher::close);
                Operation::LaunchRsiLauncher { launcher: folder.join(launcher::PROGRAM), affinity }
            }
            other => return Err(HostError::invalid(format!("no such operation: {other}"))),
        };
        elevator.run(&[operation]).map_err(|error| not_done(&error))?;
        // In the user's own part of the registry, which another administrator
        // doesn't see.
        if let Some(Err(error)) = anti_cheat.map(|game| mark_anti_cheat(&game)) {
            tracing::warn!(%error, "the launcher is not told about EasyAntiCheat");
        }
        Ok(Json::Null)
    }

    fn open_game_folder(&self, game: &Path) -> Option<Result<(), HostError>> {
        match Elevator::default().run(&[Operation::GrantGameAccess { game: game.to_owned() }]) {
            Ok(_) => Some(Ok(())),
            Err(Error::Unavailable | Error::Invalid(_)) => None,
            Err(error) => Some(Err(not_done(&error))),
        }
    }

    fn change_game_files(
        &self,
        game: &Path,
        changes: &[(&str, Option<&str>)],
        refused: std::io::ErrorKind,
    ) -> Option<Result<(), HostError>> {
        if !sctoolbox_elevate::rights_may_help(refused) {
            return None;
        }
        let change = |(path, text): &(&str, Option<&str>)| match text {
            Some(text) => FileChange::Write { path: (*path).into(), text: (*text).into() },
            None => FileChange::Remove { path: (*path).into() },
        };
        let changes = changes.iter().map(change).collect();
        match Elevator::default().run(&[Operation::ChangeGameFiles { game: game.to_owned(), changes }]) {
            Ok(_) => Some(Ok(())),
            // Not a file that is changed with these rights.
            Err(Error::Unavailable | Error::Invalid(_)) => None,
            Err(error) => Some(Err(not_done(&error))),
        }
    }
}

fn not_done(error: &Error) -> HostError {
    let kind = match error {
        Error::Unavailable => ErrorKind::Unavailable,
        Error::Cancelled => ErrorKind::Cancelled,
        _ => ErrorKind::Failed,
    };
    HostError::new(kind, error.to_string())
}

impl Library for Host {
    fn versions(&self, language: Language) -> anyhow::Result<(Vec<Version>, bool)> {
        self.api().translations_or_kept(language, &self.translations())
    }

    fn is_kept(&self, name: &str) -> bool {
        Api::has_translation(name, &self.translations())
    }

    fn translation(&self, name: &str, progress: &mut dyn FnMut(u64, Option<u64>)) -> anyhow::Result<String> {
        self.api().translation(name, &self.translations(), progress)
    }

    fn games(&self) -> Vec<PathBuf> {
        lock(&self.told).installs.clone()
    }

    fn english(&self, game: PathBuf, unpacking: &mut dyn FnMut()) -> anyhow::Result<String> {
        Repository::new(game, sctoolbox_keybindings::App::cache(self)).english(unpacking)
    }

    fn locale(&self) -> String {
        lock(&self.told).language.clone()
    }
}

impl sctoolbox_keybindings::App for Host {
    fn write_with_rights(
        &self,
        game: &Path,
        files: &[(String, String)],
        refused: std::io::ErrorKind,
    ) -> Option<Result<(), HostError>> {
        let changes: Vec<_> = files.iter().map(|(path, text)| (path.as_str(), Some(text.as_str()))).collect();
        self.change_game_files(game, &changes, refused)
    }

    fn installation(&self) -> Option<PathBuf> {
        self.game()
    }

    fn cache(&self) -> PathBuf {
        self.folder.join("cache/keybindings")
    }

    fn aliases(&self) -> Aliases {
        let file = std::fs::read(self.aliases_file()).ok();
        file.and_then(|json| serde_json::from_slice(&json).ok()).unwrap_or_default()
    }

    fn keep_aliases(&self, aliases: Aliases) {
        let kept = serde_json::to_vec_pretty(&aliases)
            .map_err(std::io::Error::from)
            .and_then(|json| std::fs::write(self.aliases_file(), json));
        if let Err(error) = kept {
            tracing::error!(%error, "names of sticks not saved");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::affinity;
    use sctoolbox_telemetry::Service;
    use std::{env, fs, path::Path};

    /// `packages/api/host.json` of the plugins repository, when that is beside.
    /// There both SDKs are compared with it. `UPDATE=1` writes it.
    #[test]
    fn the_sdks_know_everything_the_app_offers() {
        let plugins = env::var_os("SCTOOLBOX_PLUGINS").map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../plugins"),
            std::path::PathBuf::from,
        );
        let list = plugins.join("packages/api/host.json");
        if !list.parent().is_some_and(Path::is_dir) {
            return;
        }
        let root = env::temp_dir().join(format!("sctoolbox-interface-{}", std::process::id()));
        let telemetry = Service::open(root.join("telemetry.json"));
        let store =
            super::open(None, Default::default(), Default::default(), root.join("state"), None, telemetry, None);
        let interface = format!("{:#}\n", store.modules().interface());
        drop(store);
        let _ = fs::remove_dir_all(root);
        if env::var_os("UPDATE").is_some() {
            fs::write(&list, &interface).unwrap();
        }
        assert_eq!(fs::read_to_string(&list).unwrap_or_default(), interface, "UPDATE=1 writes {}", list.display());
    }

    #[test]
    fn processors_are_left_out_by_their_number() {
        assert_eq!(affinity(24, &(16..24).collect::<Vec<_>>()).unwrap(), Some(0xFFFF));
        assert_eq!(affinity(4, &[0, 2, 2]).unwrap(), Some(0b1010));
        assert_eq!(affinity(64, &[63]).unwrap(), Some(u64::MAX >> 1));
        // Nothing to leave out, or nothing that is there.
        for (processors, without) in [(24, &[][..]), (128, &[]), (8, &[8, 64, 1000])] {
            assert_eq!(affinity(processors, without).unwrap(), None);
        }
        for (processors, without) in [(2, &[0, 1][..]), (0, &[1]), (128, &[1])] {
            assert!(affinity(processors, without).is_err());
        }
    }
}
