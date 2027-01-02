//! The plugins of this installation: which there are, what the user agreed to,
//! their pages and workers.

mod overlay;
mod server;
mod shared;
mod sound;

pub use overlay::{Game, Overlay, OverlayItem, Screen};
pub use server::{Choice, PairProblem, Saved as ServerSaved, ServerItem, ServerProblem};

use crate::canvas::Metrics;
use crate::catalogue::{Catalogue, FetchError, Picture, Release};
use crate::download::{Part, Progress};
use crate::manifest::{Api, Channel, EventName, Manifest, Misfit, Place, Right, Shown, TriggerEntry, WorkerEntry};
use crate::module::{ErrorKind, HostError};
use crate::modules::{Modules, text};
use crate::native::{AppEvents, Http, Pins, Shell, modules};
use crate::package::{Package, PackageError, Refusal};
use crate::pictures::Pictures;
use crate::places::{Elevate, SharedApp};
use crate::session::{Kind, Script, Session, Start, State, Stop, language};
use crate::signing::{Keys, sha512};
use rayon::prelude::*;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct Config {
    /// The app's folder for plugins: packages, their data and `plugins.json`.
    pub folder: PathBuf,
    /// Where the packages are that come with the app, signed as all others.
    pub bundled: Option<PathBuf>,
    pub app: SharedApp,
    pub http: Arc<dyn Http>,
    pub elevate: Arc<dyn Elevate>,
    pub keys: Keys,
    /// Where the catalogue is.
    pub base: String,
    /// The one channel every plugin follows, whatever was chosen for it.
    pub only: Option<Channel>,
    /// The abilities of particular domains, such as the keybindings.
    pub extend: Box<dyn FnOnce(Modules) -> Modules + Send>,
    /// Something in [`Plugins::list`] changed.
    pub changed: Arc<dyn Fn() + Send + Sync>,
}

/// `plugins.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Saved {
    plugins: BTreeMap<String, Record>,
    /// The highest index seen of each channel.
    serials: BTreeMap<String, u64>,
    developer: bool,
    /// What came with the app and the user removed: an update of the app
    /// doesn't bring it back.
    removed: BTreeSet<String>,
    /// The plugins in the navigation, from the top.
    pins: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Record {
    enabled: bool,
    channel: Channel,
    granted: Vec<Right>,
    /// A package of it is here, which was downloaded. Without, it comes with
    /// the app or is in development.
    installed: bool,
    /// What the user agreed to for the one in development.
    dev_granted: Vec<Right>,
    /// Its overlay is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    overlay: Option<overlay::On>,
    /// What the user decided about its server.
    #[serde(skip_serializing_if = "is_unused")]
    server: server::Saved,
    /// When each worker ran last, in seconds since 1970.
    ran: BTreeMap<String, u64>,
}

fn is_unused(server: &server::Saved) -> bool {
    *server == server::Saved::default()
}

/// Why a plugin is there and doesn't run.
#[derive(Clone, Debug, PartialEq)]
pub enum Problem {
    /// Missing, altered, or not for this app.
    Broken(String),
    /// It asks for more than the user agreed to.
    NeedsConsent,
    /// It is for other systems.
    NotHere,
    /// Made for another version of the app.
    Misfit(Misfit),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum WorkerState {
    #[default]
    Waiting,
    Running,
    /// Three runs in a row failed: not started again until the plugin is
    /// turned off and on, or the app starts anew.
    GivenUp,
}

/// A plugin as the list shows it.
#[derive(Clone)]
pub struct Item {
    pub id: String,
    /// `None` when the package can't be read.
    pub package: Option<Arc<Package>>,
    pub enabled: bool,
    pub channel: Channel,
    pub problem: Option<Problem>,
    pub update: Option<Release>,
    /// A newer version that only runs on a newer app.
    pub beyond: Option<Release>,
    /// It comes with the app.
    pub preinstalled: bool,
    pub workers: Vec<(WorkerEntry, WorkerState)>,
    /// Its page was closed, and isn't done yet.
    pub behind: bool,
    /// `None` when it has none.
    pub overlay: Option<OverlayItem>,
    /// `None` when it has none.
    pub server: Option<ServerItem>,
}

/// A checked package the user hasn't agreed to yet.
pub struct Offer {
    pub package: Arc<Package>,
    /// Where it is until it is installed; gone with this. `None` for a folder.
    file: Option<Part>,
    channel: Channel,
    /// What is installed now.
    pub from: Option<Version>,
    /// Everything it may do, and which of it is new.
    pub shown: Vec<(Shown, bool)>,
    /// Its source isn't public, and the user hasn't agreed to that yet.
    pub closes: bool,
}

impl Offer {
    /// Older than what is installed: only with the user's word for it.
    pub fn is_downgrade(&self) -> bool {
        self.from.as_ref().is_some_and(|from| self.package.manifest.version < *from)
    }

    /// Whether there is anything to agree to.
    pub fn asks(&self) -> bool {
        self.from.is_none() || self.closes || self.shown.iter().any(|(_, new)| *new)
    }
}

#[derive(Debug)]
pub enum InstallError {
    Fetch(FetchError),
    Package(PackageError),
    /// A downgrade nobody agreed to.
    Older,
    NotListed,
    /// Made for another version of the app.
    Misfit(Misfit),
    Disk(std::io::Error),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fetch(error) => error.fmt(f),
            Self::Package(error) => error.fmt(f),
            Self::Older => f.write_str("that is older than what is installed"),
            Self::NotListed => f.write_str("the catalogue doesn't have it"),
            Self::Misfit(misfit) => crate::manifest::ManifestError::Misfit(*misfit).fmt(f),
            Self::Disk(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<PackageError> for InstallError {
    fn from(error: PackageError) -> Self {
        match error.refusal {
            Refusal::Misfit(misfit) => Self::Misfit(misfit),
            _ => Self::Package(error),
        }
    }
}

impl From<std::io::Error> for InstallError {
    fn from(error: std::io::Error) -> Self {
        Self::Disk(error)
    }
}

impl Saved {
    /// Something that comes with the app.
    fn add(&mut self, id: &str) {
        self.removed.remove(id);
        self.plugins.insert(id.into(), Record { enabled: true, ..Record::default() });
    }
}

/// The packages in a folder of the app. In builds for development also the
/// unsigned folders in it.
fn bundled(folder: &Path, keys: &Keys, modules: &Modules) -> BTreeMap<String, Arc<Package>> {
    let entries = std::fs::read_dir(folder).inspect_err(|error| tracing::warn!(%error, "no plugins with the app"));
    let paths: Vec<_> = entries.into_iter().flatten().filter_map(|entry| Some(entry.ok()?.path())).collect();
    let open = |path: &PathBuf| {
        let package = if path.extension().is_some_and(|extension| extension == "sctplug") {
            Package::open(path, keys, modules)
        } else if cfg!(debug_assertions) && path.is_dir() {
            Package::from_folder(path, modules)
        } else {
            return None;
        };
        let package = package
            .inspect_err(|error| tracing::error!(path = %path.display(), %error, "a plugin that comes with the app"));
        package.ok().map(|package| (package.manifest.id.clone(), Arc::new(package)))
    };
    paths.par_iter().filter_map(open).collect()
}

#[derive(Clone)]
pub struct Plugins(Arc<Inner>);

struct Inner {
    folder: PathBuf,
    app: SharedApp,
    http: Arc<dyn Http>,
    pictures: Arc<Pictures>,
    keys: Keys,
    base: String,
    only: Option<Channel>,
    modules: Modules,
    metrics: Arc<Metrics>,
    events: AppEvents,
    changed: Arc<dyn Fn() + Send + Sync>,
    saved: Mutex<Saved>,
    /// The list on disk couldn't be read: it is kept before it is written anew.
    unread: AtomicBool,
    /// What comes with the app.
    bundled: BTreeMap<String, Arc<Package>>,
    /// The pins again, for the plugins that ask.
    pins: Pins,
    /// The unsigned folders of plugins in development; none outside of
    /// developer mode.
    dev: Mutex<BTreeMap<String, PathBuf>>,
    packages: Mutex<BTreeMap<String, Result<Arc<Package>, Problem>>>,
    catalogues: Mutex<HashMap<Channel, Arc<Catalogue>>>,
    pages: Mutex<HashMap<String, Weak<Session>>>,
    /// Closed ones that still have something to do.
    behind: Mutex<HashMap<String, Arc<Session>>>,
    /// One look at a time: two would start the same worker twice.
    looks: Mutex<()>,
    /// The games' logs as they were last seen.
    logs: Mutex<HashMap<PathBuf, Option<(u64, SystemTime)>>>,
    /// What workers posted while no page was open.
    posts: Mutex<HashMap<String, VecDeque<(String, Json)>>>,
    runs: Mutex<HashMap<(String, String), Run>>,
    overlays: overlay::Overlays,
    servers: server::Servers,
}

#[derive(Default)]
struct Run {
    session: Option<Session>,
    failures: u32,
    /// What is to start it, one after the other.
    due: VecDeque<Json>,
    /// Not before, in seconds since 1970, unless the plugin asks for it.
    rest: u64,
    log: Vec<String>,
}

/// Between two runs of a worker that start by themselves.
const REST: u64 = 30;
/// Runs a plugin has asked for and that wait.
const MAX_DUE: usize = 32;
const FAILURES: u32 = 3;
const POSTS: usize = 32;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Replaces a file in one step and makes its folder.
pub(crate) fn write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let part = path.with_extension("part");
    let mut file = std::fs::File::create(&part)?;
    std::io::Write::write_all(&mut file, data)?;
    // Else the name may be there before the content, when the power goes.
    file.sync_all()?;
    drop(file);
    std::fs::rename(&part, path)
}

/// What is in a file of ours; the default without one, or when it is damaged: then
/// it is put aside. An error where it can't be read, such as while another
/// program holds it: it must not be written over.
pub(crate) fn read<T: Default + serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<(T, Found)> {
    let mut tries = 0;
    let json = loop {
        match std::fs::read(path) {
            Ok(json) => break json,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((T::default(), Found::Nothing)),
            Err(_) if tries < 5 => tries += 1,
            Err(error) => return Err(error),
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    match serde_json::from_slice(&json) {
        Ok(content) => Ok((content, Found::Whole)),
        Err(error) => {
            tracing::error!(%error, "{} is damaged", path.display());
            put_aside(path)?;
            Ok((T::default(), Found::Damaged))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    Nothing,
    Whole,
    Damaged,
}

fn put_aside(path: &Path) -> std::io::Result<()> {
    std::fs::rename(path, path.with_extension("broken.json"))
}

/// The plugins whose packages are in the folder.
fn packages(folder: &Path) -> impl Iterator<Item = String> + use<> {
    let all = std::fs::read_dir(folder.join("packages")).into_iter().flatten().flatten().map(|entry| entry.path());
    all.filter(|path| path.extension().is_some_and(|end| end == "sctplug"))
        .filter_map(|path| Some(path.file_stem()?.to_str()?.to_owned()))
}

fn clock() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

impl Plugins {
    pub fn open(config: Config) -> Self {
        let data = config.folder.join("data");
        let events = AppEvents::default();
        let metrics = Arc::new(Metrics::new(config.app.font()));
        let pins = Pins::default();
        let modules = modules(&config.app, &data, config.http.clone(), config.elevate, &events);
        let own = shared::Link::default();
        let modules = modules
            .with(Shell::new(config.app.clone(), pins.clone()))
            .with(overlay::OverlayModule(own.clone()))
            .with(server::ServerModule(own.clone()))
            .with(sound::Sound(own.clone()));
        let modules = (config.extend)(modules);
        let list = config.folder.join("plugins.json");
        let saved = read(&list).inspect_err(|error| tracing::error!(%error, "plugins.json not read"));
        let unread = saved.is_err();
        let (mut saved, found): (Saved, Found) = saved.unwrap_or((Saved::default(), Found::Damaged));
        let lost = found != Found::Whole;
        if lost {
            // The packages are still there: each is asked about again, as if new.
            for id in packages(&config.folder) {
                saved.add(&id);
                saved.plugins.entry(id).or_default().installed = true;
            }
        }
        pins.set(&saved.pins);
        // Downloads that were under way when the app ended.
        let left = std::fs::read_dir(config.folder.join("packages")).into_iter().flatten().flatten();
        for path in left.map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|end| end == "part")) {
            drop(Part(path));
        }
        let bundled = config.bundled.map(|folder| bundled(&folder, &config.keys, &modules)).unwrap_or_default();
        let plugins = Self(Arc::new(Inner {
            folder: config.folder,
            bundled,
            pins,
            app: config.app,
            pictures: Pictures::new(config.http.clone(), data),
            http: config.http,
            keys: config.keys,
            base: config.base,
            only: config.only,
            modules,
            metrics,
            events,
            changed: config.changed,
            saved: Mutex::new(saved),
            unread: AtomicBool::new(unread),
            dev: Mutex::default(),
            packages: Mutex::default(),
            catalogues: Mutex::default(),
            pages: Mutex::default(),
            behind: Mutex::default(),
            looks: Mutex::default(),
            logs: Mutex::default(),
            posts: Mutex::default(),
            runs: Mutex::default(),
            overlays: overlay::Overlays::default(),
            servers: server::Servers::default(),
        }));
        own.set(&plugins.0);
        if lost && !lock(&plugins.0.saved).plugins.is_empty() {
            let place = |saved: &mut Saved| {
                let ids: Vec<_> = saved.plugins.keys().filter(|id| plugins.in_tabs(id)).cloned().collect();
                let ids: Vec<_> = ids.into_iter().filter(|id| !saved.pins.contains(id)).collect();
                saved.pins.extend(ids);
            };
            plugins.save(place).unwrap_or_else(|error| tracing::warn!(%error, "plugins.json not written"));
        }
        let new = |saved: &Saved| {
            let known = |id: &&String| !saved.plugins.contains_key(*id) && !saved.removed.contains(*id);
            plugins.0.bundled.keys().filter(known).cloned().collect::<Vec<_>>()
        };
        let new = new(&lock(&plugins.0.saved));
        if !new.is_empty() {
            let added = plugins.save(|saved| new.iter().for_each(|id| plugins.add(saved, id)));
            added.unwrap_or_else(|error| tracing::warn!(%error, "plugins.json not written"));
        }
        plugins.0.pins.set(&plugins.pins());
        plugins.look_for_dev().unwrap_or_else(|error| tracing::warn!(%error, "plugins.json not written"));
        let ids: Vec<_> = lock(&plugins.0.saved).plugins.keys().cloned().collect();
        // Checking a large one takes a moment: they don't wait for each other.
        ids.par_iter().for_each(|id| plugins.load(id));
        plugins
    }

    /// Reads a plugin from disk and checks it again: what is there may have
    /// been changed since. Of what comes with the app the newer one counts, its
    /// own or the one that was downloaded.
    fn load(&self, id: &str) {
        if !self.is_here(&lock(&self.0.saved), id) {
            lock(&self.0.packages).remove(id);
            return;
        }
        let dev = lock(&self.0.dev).get(id).cloned();
        let broken = |text: &str| Problem::Broken(text.into());
        let open = || {
            let package = match &dev {
                Some(folder) => Package::from_folder(folder, &self.0.modules),
                None => Package::open(&self.0.file(id), &self.0.keys, &self.0.modules),
            };
            let package = package.map_err(|error| match error.refusal {
                Refusal::Misfit(misfit) => Problem::Misfit(misfit),
                _ => broken(&error.to_string()),
            })?;
            let same = package.manifest.id == id;
            if same { Ok(Arc::new(package)) } else { Err(broken("this is another plugin's package")) }
        };
        let own = open();
        let package = match self.0.bundled.get(id).filter(|_| dev.is_none()) {
            Some(bundled) if own.as_ref().is_ok_and(|own| own.manifest.version > bundled.manifest.version) => own,
            Some(bundled) => Ok(bundled.clone()),
            None => own,
        };
        lock(&self.0.packages).insert(id.into(), package);
    }

    /// What the user agreed to. What comes with the app is agreed to with it.
    fn agreed(&self, id: &str, package: Option<&Arc<Package>>) -> Vec<Right> {
        let record = lock(&self.0.saved).plugins.get(id).cloned().unwrap_or_default();
        if self.is_dev(id) {
            return record.dev_granted;
        }
        let mut rights = record.granted;
        let bundled = self.0.bundled.get(id).zip(package).filter(|(bundled, package)| Arc::ptr_eq(bundled, package));
        rights.extend(bundled.map(|(bundled, _)| bundled.manifest.rights()).unwrap_or_default());
        rights
    }

    fn save(&self, change: impl FnOnce(&mut Saved)) -> std::io::Result<()> {
        let mut saved = lock(&self.0.saved);
        let mut changed = saved.clone();
        change(&mut changed);
        let json = serde_json::to_vec_pretty(&changed)?;
        let list = self.0.folder.join("plugins.json");
        if self.0.unread.load(Ordering::Relaxed) {
            put_aside(&list)?;
            self.0.unread.store(false, Ordering::Relaxed);
        }
        write(&list, &json)?;
        *saved = changed;
        Ok(())
    }

    fn changed(&self) {
        (self.0.changed)();
    }

    pub fn modules(&self) -> &Modules {
        &self.0.modules
    }

    pub fn list(&self) -> Vec<Item> {
        let (saved, packages) = (lock(&self.0.saved).clone(), lock(&self.0.packages).clone());
        let (catalogues, dev) = (lock(&self.0.catalogues).clone(), lock(&self.0.dev).clone());
        let behind: HashSet<String> = lock(&self.0.behind).keys().cloned().collect();
        let runs = lock(&self.0.runs);
        let item = |(id, record): (&String, &Record)| {
            let package = packages.get(id).cloned().unwrap_or_else(|| Err(Problem::Broken("not loaded".into())));
            let problem = self.problem(id, &package);
            let package = package.ok();
            let workers = package.iter().flat_map(|package| &package.manifest.workers).map(|worker| {
                let state = match runs.get(&(id.clone(), worker.id.clone())) {
                    Some(run) if run.session.is_some() => WorkerState::Running,
                    Some(run) if run.failures >= FAILURES => WorkerState::GivenUp,
                    _ => WorkerState::Waiting,
                };
                (worker.clone(), state)
            });
            let workers = workers.collect();
            let overlay = package.as_ref().and_then(|package| package.manifest.overlay.as_ref());
            let overlay = overlay.map(|_| self.overlay_item(id, record.overlay));
            let server = package
                .as_ref()
                .filter(|package| package.manifest.server.is_some())
                .map(|package| self.server_item(id, |capability| package.manifest.declares(capability)));
            let follows = self.0.only.unwrap_or(record.channel);
            let newer = |release: &&Release| {
                release.id == *id
                    && release.runs_here()
                    && package.as_ref().is_none_or(|package| release.version > package.manifest.version)
            };
            let catalogue = catalogues.get(&follows).filter(|_| !dev.contains_key(id));
            let fits = |release: &&Release| newer(release) && release.api.check().is_ok();
            let update = catalogue.and_then(|catalogue| catalogue.best(id)).filter(fits).cloned();
            let later = |release: &&Release| {
                newer(release)
                    && release.api.check().is_err()
                    && update.as_ref().is_none_or(|own| release.version > own.version)
            };
            let beyond = catalogue.and_then(|catalogue| catalogue.plugins.iter().find(later)).cloned();
            let channel = if dev.contains_key(id) { Channel::Dev } else { follows };
            let preinstalled = self.0.bundled.contains_key(id);
            let enabled = record.enabled;
            let behind = behind.contains(id);
            let id = id.clone();
            Item {
                id,
                package,
                enabled,
                channel,
                problem,
                update,
                beyond,
                preinstalled,
                workers,
                behind,
                overlay,
                server,
            }
        };
        saved.plugins.iter().filter(|(id, _)| self.is_here(&saved, id)).map(item).collect()
    }

    /// The catalogue as it was last fetched.
    pub fn catalogue(&self, channel: Channel) -> Option<Arc<Catalogue>> {
        lock(&self.0.catalogues).get(&channel).cloned()
    }

    /// Fetches the catalogue. Blocks.
    pub fn refresh(&self, channel: Channel) -> Result<Arc<Catalogue>, InstallError> {
        let catalogue = Catalogue::fetch(&*self.0.http, &self.0.base, channel, &self.0.keys, clock());
        let catalogue = Arc::new(catalogue.map_err(InstallError::Fetch)?);
        let seen = lock(&self.0.saved).serials.get(channel.name()).copied().unwrap_or_default();
        if catalogue.serial < seen {
            let detail = format!("index {} is older than {seen}, which was here before", catalogue.serial);
            return Err(InstallError::Fetch(FetchError::Refused(detail)));
        }
        if catalogue.serial > seen {
            self.save(|saved| {
                saved.serials.insert(channel.name().into(), catalogue.serial);
            })?;
        }
        if let Some(days) = catalogue.ends_in(clock()) {
            let channel = channel.name();
            tracing::warn!(
                channel,
                days,
                "the plugin index ends soon and wasn't renewed: then nothing can be installed or updated"
            );
        }
        lock(&self.0.catalogues).insert(channel, catalogue.clone());
        self.changed();
        Ok(catalogue)
    }

    /// A picture of the catalogue; kept, so that it comes from the net once.
    /// Blocks.
    pub fn offered_picture(&self, picture: &Picture) -> Result<Vec<u8>, InstallError> {
        let kept = self.0.folder.join("pictures").join(&picture.sha512[..32]);
        if let Some(file) = std::fs::read(&kept).ok().filter(|file| sha512(file) == picture.sha512) {
            return Ok(file);
        }
        let file = picture.fetch(&*self.0.http, &self.0.base).map_err(InstallError::Fetch)?;
        write(&kept, &file)?;
        Ok(file)
    }

    /// Downloads and checks a plugin, without installing it. Blocks. What it
    /// may do comes from the signed manifest, not from the catalogue. `progress`
    /// shows how far it is, and ends it.
    pub fn offer(&self, id: &str, channel: Channel, progress: &Progress) -> Result<Offer, InstallError> {
        // One that ran out while the program was open counts no more.
        let catalogue = match self.catalogue(channel).filter(|catalogue| catalogue.expires >= clock()) {
            Some(catalogue) => catalogue,
            None => self.refresh(channel)?,
        };
        let release = catalogue.best(id).ok_or(InstallError::NotListed)?;
        release.api.check().map_err(InstallError::Misfit)?;
        // Another one may be under way for the same plugin.
        static LAST: AtomicU64 = AtomicU64::new(0);
        let name = format!("{id}-{}.part", LAST.fetch_add(1, Ordering::Relaxed));
        let folder = self.0.folder.join("packages");
        std::fs::create_dir_all(&folder)?;
        let file = release.fetch(&self.0.http, &self.0.base, &folder.join(name), progress);
        let file = file.map_err(InstallError::Fetch)?;
        let package = Package::open(&file.0, &self.0.keys, &self.0.modules)?;
        let manifest = &package.manifest;
        if manifest.id != id || manifest.version != release.version || manifest.channel != Some(channel) {
            let detail = format!("got {} {} ({:?})", manifest.id, manifest.version, manifest.channel);
            return Err(InstallError::Package(PackageError::new(Refusal::NotAskedFor, detail)));
        }
        Ok(self.make_offer(package, Some(file), channel))
    }

    fn problem(&self, id: &str, package: &Result<Arc<Package>, Problem>) -> Option<Problem> {
        let package = match package {
            Ok(package) => package,
            Err(problem) => return Some(problem.clone()),
        };
        if !package.manifest.runs_here() {
            return Some(Problem::NotHere);
        }
        let agreed = self.agreed(id, Some(package));
        let agreed = package.manifest.rights().iter().all(|right| agreed.contains(right));
        (!agreed).then_some(Problem::NeedsConsent)
    }

    fn make_offer(&self, package: Package, file: Option<Part>, channel: Channel) -> Offer {
        let id = &package.manifest.id;
        let installed = lock(&self.0.packages).get(id).cloned().and_then(Result::ok);
        let granted = self.agreed(id, installed.as_ref());
        let shown = |declared: &crate::manifest::Declared| {
            Some((self.0.modules.describe(declared).ok()?, !granted.contains(&declared.right())))
        };
        let mut shown: Vec<_> = package.manifest.capabilities.iter().filter_map(shown).collect();
        shown.sort_by_key(|(item, _)| std::cmp::Reverse(item.risk));
        let was_closed = installed.as_ref().is_some_and(|installed| installed.manifest.is_closed());
        let closes = package.manifest.is_closed() && !was_closed;
        let from = installed.map(|installed| installed.manifest.version.clone());
        Offer { package: Arc::new(package), file, channel, from, shown, closes }
    }

    /// Installs what the user agreed to, and turns it on.
    pub fn install(&self, offer: Offer, allow_downgrade: bool) -> Result<(), InstallError> {
        if offer.is_downgrade() && !allow_downgrade {
            return Err(InstallError::Older);
        }
        let id = offer.package.manifest.id.clone();
        self.stop(&id);
        let file = offer.file.as_ref().ok_or_else(|| std::io::Error::other("a folder can't be installed"))?;
        std::fs::rename(&file.0, self.0.file(&id))?;
        self.save(|saved| {
            saved.removed.remove(&id);
            let record =
                saved.plugins.entry(id.clone()).or_insert_with(|| Record { enabled: true, ..Record::default() });
            // Not the user's choice: a final version goes on with what that was.
            if self.0.only.is_none() {
                record.channel = offer.channel;
            }
            record.granted = offer.package.manifest.rights();
            record.installed = true;
        })?;
        self.load(&id);
        self.changed();
        Ok(())
    }

    /// The user agrees to what the installed version asks for.
    pub fn consent(&self, id: &str) -> std::io::Result<()> {
        let package = lock(&self.0.packages).get(id).cloned();
        if let Some(Ok(package)) = package {
            self.save(|saved| {
                let dev = self.is_dev(id);
                if let Some(record) = saved.plugins.get_mut(id) {
                    let granted = if dev { &mut record.dev_granted } else { &mut record.granted };
                    *granted = package.manifest.rights();
                }
            })?;
            self.changed();
        }
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> std::io::Result<()> {
        if !enabled {
            self.stop(id);
        }
        lock(&self.0.runs).retain(|(plugin, _), _| plugin != id);
        self.save(|saved| {
            if let Some(record) = saved.plugins.get_mut(id) {
                record.enabled = enabled;
            }
        })?;
        if !enabled {
            // One that started meanwhile.
            self.stop(id);
        }
        self.changed();
        Ok(())
    }

    /// Which builds to follow from now on. What is installed stays until an
    /// update, or a downgrade the user asks for.
    pub fn set_channel(&self, id: &str, channel: Channel) -> std::io::Result<()> {
        self.save(|saved| {
            if let Some(record) = saved.plugins.get_mut(id) {
                record.channel = channel;
            }
        })?;
        self.changed();
        Ok(())
    }

    /// Something that comes with the app, with its place in the navigation.
    fn add(&self, saved: &mut Saved, id: &str) {
        saved.add(id);
        if self.in_tabs(id) && !saved.pins.iter().any(|other| other == id) {
            saved.pins.push(id.into());
        }
    }

    /// It comes with the app and has a place in the navigation from the start.
    fn in_tabs(&self, id: &str) -> bool {
        self.0.bundled.get(id).is_some_and(|package| package.manifest.places.contains(&Place::Tabs))
    }

    /// What came with the app and was removed.
    pub fn removed(&self) -> Vec<Arc<Package>> {
        let saved = lock(&self.0.saved).clone();
        let gone = saved.removed.iter().filter(|id| !self.is_here(&saved, id));
        gone.filter_map(|id| self.0.bundled.get(id).cloned()).collect()
    }

    /// Takes one of those back, without the network.
    pub fn restore(&self, id: &str) -> std::io::Result<()> {
        if self.0.bundled.contains_key(id) {
            self.save(|saved| self.add(saved, id))?;
            self.0.pins.set(&self.pins());
            self.load(id);
            self.changed();
        }
        Ok(())
    }

    /// The plugins in the navigation, from the top.
    pub fn pins(&self) -> Vec<String> {
        lock(&self.0.saved).pins.clone()
    }

    pub fn set_pins(&self, mut pins: Vec<String>) -> std::io::Result<()> {
        let mut seen = BTreeSet::new();
        pins.retain(|id| seen.insert(id.clone()));
        self.save(|saved| {
            pins.retain(|id| saved.plugins.contains_key(id) || self.0.bundled.contains_key(id));
            saved.pins = pins;
        })?;
        self.0.pins.set(&self.pins());
        self.changed();
        Ok(())
    }

    /// Puts it at the end of the navigation, or takes it out.
    pub fn set_pinned(&self, id: &str, pinned: bool) -> std::io::Result<()> {
        let mut pins = self.pins();
        pins.retain(|other| pinned || other != id);
        pins.extend(pinned.then(|| id.to_string()));
        self.set_pins(pins)
    }

    /// With everything it stored. What comes with the app keeps its place in the
    /// navigation: pressed there, the app offers to put it back.
    pub fn remove(&self, id: &str) -> std::io::Result<()> {
        if self.is_dev(id) {
            return Err(std::io::Error::other("a plugin in development goes with its folder"));
        }
        self.stop(id);
        self.save(|saved| {
            saved.plugins.remove(id);
            saved.pins.retain(|other| other != id || self.0.bundled.contains_key(id));
            if self.0.bundled.contains_key(id) {
                saved.removed.insert(id.into());
            }
        })?;
        // One that started meanwhile.
        self.stop(id);
        self.0.pins.set(&self.pins());
        lock(&self.0.packages).remove(id);
        let gone = |result: std::io::Result<()>| match result {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
        gone(std::fs::remove_file(self.0.file(id)))?;
        gone(std::fs::remove_dir_all(self.0.folder.join("data").join(id)))?;
        self.changed();
        Ok(())
    }

    pub fn developer(&self) -> bool {
        lock(&self.0.saved).developer
    }

    /// Developer mode: unsigned plugins from [`Self::dev_folder`]. Turning it
    /// off stops them, and what they stood in for is back.
    pub fn set_developer(&self, on: bool) -> std::io::Result<()> {
        self.save(|saved| saved.developer = on)?;
        if on {
            std::fs::create_dir_all(self.dev_folder())?;
        }
        self.refresh_dev().map(drop)
    }

    /// Where plugins in development are: a folder for each, as their build
    /// makes it.
    pub fn dev_folder(&self) -> PathBuf {
        self.0.folder.join("dev")
    }

    fn is_dev(&self, id: &str) -> bool {
        lock(&self.0.dev).contains_key(id)
    }

    /// Whether there is anything of a plugin that has a record.
    fn is_here(&self, saved: &Saved, id: &str) -> bool {
        let record = saved.plugins.get(id);
        let bundled = || self.0.bundled.contains_key(id) && !saved.removed.contains(id);
        record.is_some_and(|record| record.installed || bundled() || self.is_dev(id))
    }

    /// Reads the plugins in development again, all of them, and ends what runs
    /// of them. Returns their ids. One that asks for something the user didn't
    /// agree to waits for that.
    pub fn refresh_dev(&self) -> std::io::Result<Vec<String>> {
        let before: Vec<String> = lock(&self.0.dev).keys().cloned().collect();
        before.iter().for_each(|id| self.stop(id));
        self.look_for_dev()?;
        let now: Vec<String> = lock(&self.0.dev).keys().cloned().collect();
        // Also what one of them stands in for from now on.
        now.iter().for_each(|id| self.stop(id));
        before.iter().chain(&now).collect::<BTreeSet<_>>().into_iter().for_each(|id| self.load(id));
        self.changed();
        Ok(now)
    }

    /// What is in the folder now. A plugin there takes the place of one with the
    /// same id.
    fn look_for_dev(&self) -> std::io::Result<()> {
        let mut found = BTreeMap::new();
        if self.developer() {
            let entries = std::fs::read_dir(self.dev_folder()).into_iter().flatten().flatten();
            let mut folders: Vec<PathBuf> = entries.map(|entry| entry.path()).filter(|path| path.is_dir()).collect();
            folders.sort();
            for folder in folders {
                let Some(name) = folder.file_name().and_then(|name| name.to_str()) else { continue };
                let manifest = std::fs::read(folder.join("manifest.json")).ok();
                let manifest = manifest.and_then(|json| serde_json::from_slice::<Json>(&json).ok());
                let id = manifest.as_ref().and_then(|manifest| manifest["id"].as_str());
                let id = id.filter(|id| crate::manifest::is_id(id) && !found.contains_key(*id));
                // One that can't be read shows under its folder's name, with
                // what is wrong.
                found.insert(id.unwrap_or(name).to_string(), folder.clone());
            }
        }
        let new = |saved: &Saved| found.keys().any(|id| !saved.plugins.contains_key(id));
        if new(&lock(&self.0.saved)) {
            self.save(|saved| {
                for id in found.keys() {
                    saved.plugins.entry(id.clone()).or_insert_with(|| Record { enabled: true, ..Record::default() });
                }
            })?;
        }
        *lock(&self.0.dev) = found;
        Ok(())
    }

    /// What a folder would be as something to install, for pictures.
    pub fn preview(&self, folder: &Path) -> Result<Offer, InstallError> {
        let package = Package::from_folder(folder, &self.0.modules)?;
        Ok(self.make_offer(package, None, Channel::Stable))
    }

    /// Ends the plugin's page, overlay, server and workers.
    pub fn stop(&self, id: &str) {
        self.0.overlays.stop(id);
        self.0.servers.stop(id);
        lock(&self.0.behind).remove(id);
        let page = lock(&self.0.pages).remove(id).and_then(|page| page.upgrade());
        if let Some(page) = page {
            page.close();
        }
        let mut runs = lock(&self.0.runs);
        for (_, run) in runs.iter_mut().filter(|((plugin, _), _)| plugin == id) {
            run.session = None;
            run.due.clear();
        }
    }

    /// The plugin and what it may do, when it may run at all.
    fn ready(&self, id: &str) -> Result<(Arc<Package>, Vec<Right>), String> {
        let record = lock(&self.0.saved).plugins.get(id).cloned().ok_or("it is not installed")?;
        let package = lock(&self.0.packages).get(id).cloned().ok_or("it is not loaded")?;
        match (self.problem(id, &package), package) {
            (Some(problem), _) | (None, Err(problem)) => Err(format!("{problem:?}")),
            (None, Ok(_)) if !record.enabled => Err("it is turned off".into()),
            (None, Ok(package)) => {
                let rights = package.manifest.rights();
                Ok((package, rights))
            }
        }
    }

    fn start(&self, id: &str, script: &str, kind: Kind, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Session, String> {
        let (package, rights) = self.ready(id)?;
        // The page has no name.
        let worker = script.to_string();
        let file = match &kind {
            Kind::Overlay => {
                package.manifest.overlay.as_ref().map(|entry| entry.main.as_str()).ok_or("it has no overlay")?
            }
            Kind::Page => package.manifest.main.as_str(),
            Kind::Server => {
                package.manifest.server.as_ref().map(|entry| entry.main.as_str()).ok_or("it has no server")?
            }
            Kind::Worker(_) => {
                let entry = package.manifest.workers.iter().find(|entry| entry.id == script);
                entry.map(|entry| entry.main.as_str()).ok_or("there is no such worker")?
            }
        };
        let source = Script::File(file.into());
        let (inner, plugin) = (Arc::downgrade(&self.0), id.to_string());
        let start = Start {
            plugin: id.into(),
            script: source,
            info: self.info(&package.manifest, script),
            language: language(&package, &self.0.app.language()),
            rights,
            modules: self.0.modules.clone(),
            package: package.clone(),
            metrics: self.0.metrics.clone(),
            kind,
            wake,
            hears: {
                let (inner, plugin) = (inner.clone(), plugin.clone());
                Arc::new(move |capability| {
                    inner.upgrade().is_some_and(|inner| Plugins(inner).hears(&plugin, capability))
                })
            },
            between: Arc::new(move |op, args| {
                let gone = || HostError::new(ErrorKind::Unavailable, "the app is closing");
                Plugins(inner.upgrade().ok_or_else(gone)?).between(&plugin, &worker, op, args)
            }),
        };
        Session::start(start).map_err(|error| error.to_string())
    }

    /// `script`: see [`Self::between`].
    fn info(&self, manifest: &Manifest, script: &str) -> Json {
        let (view, size, worker) = match script {
            "" => (json!(manifest.view.kind), json!(manifest.view.size()), None),
            overlay::OVERLAY => (json!(overlay::OVERLAY), json!(self.overlay_size()), None),
            server::SERVER => (json!(server::SERVER), Json::Null, None),
            _ => (Json::Null, Json::Null, Some(script)),
        };
        let channel = manifest.channel.unwrap_or_default();
        json!({
            "version": self.0.app.version(),
            "api": manifest.api.spoken().as_ref().map(Api::to_string),
            "platform": std::env::consts::OS,
            "view": view,
            "worker": worker,
            "size": size,
            "plugin": { "id": manifest.id, "version": manifest.version, "channel": channel },
        })
    }

    /// Starts the plugin's page; the one that runs already, if any. It ends
    /// when the last handle is dropped.
    pub fn page(&self, id: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Arc<Session>, String> {
        let running = lock(&self.0.pages).get(id).and_then(Weak::upgrade);
        let behind = lock(&self.0.behind).remove(id);
        if let Some(page) = running.filter(|page| overlay::runs(page)) {
            page.front(true);
            if behind.is_some() {
                self.changed();
            }
            return Ok(page);
        }
        let page = Arc::new(self.start(id, "", Kind::Page, wake)?);
        lock(&self.0.pages).insert(id.into(), Arc::downgrade(&page));
        for (worker, data) in lock(&self.0.posts).remove(id).unwrap_or_default() {
            page.message(&data, &worker);
        }
        Ok(page)
    }

    /// Its page was closed. What it has begun it may bring to its end.
    pub fn leave(&self, id: &str, page: Arc<Session>) {
        page.focus(false);
        page.front(false);
        if page.is_busy() {
            lock(&self.0.behind).insert(id.into(), page);
            self.changed();
        }
    }

    /// Ends what the plugin's closed page still does.
    pub fn stop_behind(&self, id: &str) {
        if lock(&self.0.behind).remove(id).is_some() {
            self.changed();
        }
    }

    /// A picture from the net for a page, soon and on another thread: what
    /// `ready` is given is PNG, JPEG, WebP or SVG.
    pub fn picture(&self, page: &Session, url: &str, ready: impl FnOnce(Result<Vec<u8>, HostError>) + Send + 'static) {
        let (grants, plugin, url) = (page.grants("net.fetch"), page.plugin().to_string(), url.to_string());
        let pictures = self.0.pictures.clone();
        self.0.pictures.soon(move || ready(pictures.get(&plugin, &url, &grants)));
    }

    /// The app's language changed: open pages and running workers follow.
    pub fn language_changed(&self) {
        let locale = crate::locale::tag(&self.0.app.language());
        let pages: Vec<_> =
            lock(&self.0.pages).iter().filter_map(|(id, page)| Some((id.clone(), page.upgrade()?))).collect();
        for (id, page) in pages {
            let package = lock(&self.0.packages).get(&id).cloned();
            if let Some(Ok(package)) = package {
                page.language(&package, &self.0.app.language());
            }
        }
        for (id, session) in self.0.overlays.running() {
            if let Some(Ok(package)) = lock(&self.0.packages).get(&id) {
                session.language(package, &self.0.app.language());
            }
        }
        let packages = lock(&self.0.packages).clone();
        self.0.servers.language(|id, session| {
            if let Some(Ok(package)) = packages.get(id) {
                session.language(package, &self.0.app.language());
            }
        });
        for ((id, _), run) in lock(&self.0.runs).iter() {
            if let (Some(session), Some(Ok(package))) = (&run.session, packages.get(id)) {
                session.language(package, &self.0.app.language());
            }
        }
        // After the new messages, which the handlers may use.
        self.0.events.emit("locale", &json!({ "locale": locale }));
    }

    /// `plugin.post` and `plugin.run`, and `server.tap` for the session itself.
    /// `script`: empty for the page, `overlay`,
    /// `server`, or a worker's id.
    fn between(&self, plugin: &str, script: &str, op: &str, args: &Json) -> Result<Json, HostError> {
        match op {
            // Whether it was there. The page gets what came before it opened.
            "plugin.post" => {
                let (to, message) = (text(args, "to")?, &args["message"]);
                let from = if script.is_empty() { "page" } else { script };
                if to == from {
                    return Err(HostError::invalid("a script can't post to itself"));
                }
                match to {
                    "page" => {
                        let page =
                            lock(&self.0.pages).get(plugin).and_then(Weak::upgrade).filter(|page| overlay::runs(page));
                        if let Some(page) = page {
                            page.message(message, from);
                            return Ok(true.into());
                        }
                        let mut posts = lock(&self.0.posts);
                        let posts = posts.entry(plugin.into()).or_default();
                        if posts.len() == POSTS {
                            posts.pop_front();
                        }
                        posts.push_back((from.into(), message.clone()));
                        Ok(false.into())
                    }
                    overlay::OVERLAY => {
                        let overlay = self.0.overlays.session(plugin);
                        Ok(overlay.map(|overlay| overlay.message(message, from)).is_some().into())
                    }
                    server::SERVER => Ok(self.0.servers.post(plugin, message, from).into()),
                    _ => Err(HostError::invalid(format!("there is no {to:?} to post to"))),
                }
            }
            "plugin.run" => {
                let id = text(args, "id")?;
                let known = self
                    .ready(plugin)
                    .is_ok_and(|(package, _)| package.manifest.workers.iter().any(|entry| entry.id == id));
                if !known {
                    return Err(HostError::invalid(format!("there is no worker {id:?}")));
                }
                if !self.ask(plugin, id, json!({ "type": "manual", "data": args["data"] })) {
                    return Err(HostError::new(ErrorKind::Limit, "too many runs of the worker wait"));
                }
                let plugins = self.clone();
                std::thread::spawn(move || plugins.tick_for(clock(), false));
                Ok(Json::Null)
            }
            "server.tap" => self.tap(plugin, args),
            _ => Err(HostError::invalid(format!("{op} can't be called here"))),
        }
    }

    /// Whether there is room. The same twice is one run.
    fn ask(&self, plugin: &str, worker: &str, trigger: Json) -> bool {
        let mut runs = lock(&self.0.runs);
        let due = &mut runs.entry((plugin.into(), worker.into())).or_default().due;
        let waits = due.contains(&trigger);
        if !waits && due.len() < MAX_DUE {
            due.push_back(trigger);
            return true;
        }
        waits
    }

    /// The workers of every plugin that may run.
    fn workers(&self) -> Vec<(String, WorkerEntry)> {
        let ids: Vec<_> = lock(&self.0.saved).plugins.keys().cloned().collect();
        let of = |id: String| {
            let workers = self.ready(&id).map(|(package, _)| package.manifest.workers.clone()).unwrap_or_default();
            workers.into_iter().map(move |worker| (id.clone(), worker))
        };
        ids.into_iter().flat_map(of).collect()
    }

    /// Something happened that scripts may wait for.
    pub fn event(&self, event: EventName) {
        self.0.events.emit(event.name(), &json!({}));
        for (plugin, worker) in self.workers() {
            if worker.triggers.contains(&TriggerEntry::Event { name: event }) {
                self.ask(&plugin, &worker.id, json!({ "type": "event", "name": event }));
            }
        }
    }

    /// Starts the workers and servers that are to run with the app, and from
    /// then on the workers whose time has come, until the last handle is dropped.
    pub fn run_workers(&self) {
        for (plugin, worker) in self.workers() {
            if worker.triggers.contains(&TriggerEntry::Start) {
                self.ask(&plugin, &worker.id, json!({ "type": "start" }));
            }
        }
        let inner = Arc::downgrade(&self.0);
        std::thread::spawn(move || {
            inner.upgrade().map(Plugins).into_iter().for_each(|plugins| plugins.start_servers());
            while let Some(inner) = inner.upgrade() {
                let plugins = Plugins(inner);
                plugins.follow_logs();
                plugins.tick();
                drop(plugins);
                std::thread::sleep(Duration::from_secs(2));
            }
        });
    }

    /// Tells who listens when a game wrote to its log.
    #[doc(hidden)]
    pub fn follow_logs(&self) {
        let look = |install: crate::places::Install| {
            let file = install.path.join("Game.log");
            let seen = std::fs::metadata(&file).ok().and_then(|file| Some((file.len(), file.modified().ok()?)));
            (file, seen)
        };
        let now: HashMap<_, _> = self.0.app.installs().into_iter().map(look).collect();
        let before = std::mem::replace(&mut *lock(&self.0.logs), now.clone());
        // One that the app has only just learnt of is not a change.
        if now.iter().any(|(file, seen)| seen.is_some() && before.get(file).is_some_and(|before| before != seen)) {
            self.event(EventName::GameLogChanged);
        }
    }

    /// One look at all workers: which ended, which are due.
    pub fn tick(&self) {
        self.tick_at(clock());
    }

    /// At a time in seconds since 1970, for tests.
    #[doc(hidden)]
    pub fn tick_at(&self, time: u64) {
        self.tick_for(time, true);
    }

    /// `all`: also what is to run by itself, not only what a plugin asked for.
    fn tick_for(&self, time: u64, all: bool) {
        let _look = lock(&self.0.looks);
        let pages: Vec<_> = lock(&self.0.pages).values().filter_map(Weak::upgrade).collect();
        pages.iter().for_each(|page| page.look());
        let mut ended = {
            let mut behind = lock(&self.0.behind);
            let before = behind.len();
            behind.retain(|_, page| page.is_busy());
            behind.len() < before
        };
        {
            let mut runs = lock(&self.0.runs);
            for ((plugin, worker), run) in runs.iter_mut() {
                let Some(session) = &run.session else { continue };
                let failed = match session.state() {
                    State::Starting | State::Running => continue,
                    State::Finished | State::Stopped(Stop::Closed) => false,
                    State::Stopped(stop) => {
                        tracing::warn!(plugin, worker, ?stop, "a plugin's worker failed");
                        true
                    }
                };
                run.failures = if failed { run.failures + 1 } else { 0 };
                run.log = session.log();
                run.rest = time + REST;
                run.session = None;
                ended = true;
            }
        }
        let mut started = Vec::new();
        for (plugin, worker) in self.workers() {
            let ran = lock(&self.0.saved).plugins.get(&plugin).and_then(|record| record.ran.get(&worker.id).copied());
            let interval = worker.triggers.iter().find_map(|trigger| match trigger {
                TriggerEntry::Interval { minutes } => Some(u64::from(*minutes) * 60),
                _ => None,
            });
            // A clock set back must not keep it from running.
            if all && interval.is_some_and(|interval| ran.is_none_or(|ran| time >= ran + interval || ran > time)) {
                self.ask(&plugin, &worker.id, json!({ "type": "interval" }));
            }
            let key = (plugin.clone(), worker.id.clone());
            let trigger = {
                let mut runs = lock(&self.0.runs);
                let Some(run) = runs.get_mut(&key) else { continue };
                let may = all && run.failures < FAILURES && time >= run.rest;
                let next = run.due.iter().position(|trigger| may || trigger["type"] == "manual");
                next.filter(|_| run.session.is_none()).and_then(|next| run.due.remove(next))
            };
            let Some(trigger) = trigger else { continue };
            // The next one in line starts when this one ends.
            let inner = Arc::downgrade(&self.0);
            let wake = move || {
                let inner = inner.clone();
                std::thread::spawn(move || {
                    let plugins = inner.upgrade().map(Plugins);
                    plugins.into_iter().for_each(|plugins| plugins.tick_for(clock(), false));
                });
            };
            match self.start(&plugin, &worker.id, Kind::Worker(trigger), Arc::new(wake)) {
                Ok(session) => {
                    lock(&self.0.runs).entry(key).or_default().session = Some(session);
                    // It was turned off meanwhile, by who didn't see this one yet.
                    if self.ready(&plugin).is_err() {
                        self.stop(&plugin);
                        continue;
                    }
                    started.push((plugin, worker.id));
                }
                Err(error) => tracing::warn!(plugin, worker = worker.id, error, "a plugin's worker didn't start"),
            }
        }
        if !started.is_empty() {
            let saved = self.save(|saved| {
                for (plugin, worker) in &started {
                    if let Some(record) = saved.plugins.get_mut(plugin) {
                        record.ran.insert(worker.clone(), time);
                    }
                }
            });
            if let Err(error) = saved {
                tracing::warn!(%error, "the time of plugins' workers not saved");
            }
        }
        if ended || !started.is_empty() {
            self.changed();
        }
    }

    /// What a worker's last run wrote.
    pub fn worker_log(&self, plugin: &str, worker: &str) -> Vec<String> {
        let runs = lock(&self.0.runs);
        let run = runs.get(&(plugin.into(), worker.into()));
        run.map(|run| run.session.as_ref().map_or_else(|| run.log.clone(), Session::log)).unwrap_or_default()
    }
}

impl Inner {
    fn file(&self, id: &str) -> PathBuf {
        self.folder.join("packages").join(format!("{id}.sctplug"))
    }
}
