//! The main window's state.

use crate::{about, downloads, guide, home, input_method, launcher, localization, plugins, update, web, welcome, wine};
use anyhow::{Context, Result};
use rune::{AppHandle, El, OverlayHandle, Tx};
use rune_kit::Kit;
use sctoolbox_core::api::{Api, Hosts};
use sctoolbox_core::settings::{self, Settings};
use sctoolbox_core::usage::{Counter, Outcome, new_install};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::widgets::Menus;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

/// In the navigation's order.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tab {
    #[default]
    Home,
    Plugins,
    Settings,
    About,
    /// A plugin's page beside the navigation, opened from there.
    Pinned,
    /// The catalogue of plugins, from the list of the installed ones.
    Catalogue,
    /// Opened from the title bar and the home page, with a way back.
    Downloads,
    /// Over everything, at the first start and from the home page.
    Guide,
}

#[derive(Default)]
pub struct Main {
    pub tab: Tab,
    /// The one before, which the navigation's mark comes from.
    pub last_tab: Tab,
    /// Where the game is installed: one path for each channel.
    pub installs: Vec<String>,
    /// The chosen one; empty while there is none.
    pub install: String,
    pub scanning: bool,
    /// Something changed while it was looked for the games.
    pub scan_again: bool,
    pub menus: Menus,
    /// A message at the top of the page until it is closed.
    pub notice: Option<String>,
    /// The settings as on disk. `None` until they were read, and when that
    /// failed: then nothing is saved over them.
    pub config: Option<Settings>,
    /// Our service, made on first use on a worker thread: see [`connect`].
    pub api: Arc<OnceLock<Api>>,
    /// The anonymous usage count; tells nobody until the settings were read.
    pub usage: Counter,
    pub home: home::Home,
    pub about: about::About,
    pub update: update::Update,
    pub web: web::Web,
    pub welcome: welcome::Welcome,
    /// What the system's messages said in this run.
    pub told: std::collections::HashSet<String>,
    /// Bytes of downloads kept for localizations; `None` is unknown.
    pub cache_size: Option<u64>,
    pub asks_to_clear: bool,
    pub localization: localization::Localization,
    pub input_method: input_method::InputMethod,
    pub launcher: launcher::Launcher,
    pub guide: guide::Guide,
    pub wine: wine::Wine,
    pub downloads: downloads::Downloads,
    pub plugins: plugins::Plugins,
    /// How much of what [`Main::run`] started is not done yet.
    pub jobs: Arc<AtomicUsize>,
    /// `None` in headless runs: nothing may start then.
    pub handle: Option<Handle>,
}

/// Changes a [`Main`] from any thread: the main window's, or that of the
/// plugins' overlays.
#[derive(Clone)]
pub enum Handle {
    App(AppHandle<Main>),
    #[cfg_attr(not(target_os = "linux"), expect(dead_code, reason = "an ordinary window does"))]
    Over(OverlayHandle<Main>),
}

impl Handle {
    pub fn update(&self, change: impl FnOnce(&mut Main, &mut Tx) + Send + 'static) {
        match self {
            Self::App(handle) => handle.update(change),
            Self::Over(handle) => handle.update(change),
        }
    }

    /// For work on the window's thread that changes nothing it shows.
    pub fn update_quietly(&self, work: impl FnOnce() + Send + 'static) {
        let work = move |_: &mut Main, _: &mut Tx| {
            work();
            false
        };
        match self {
            Self::App(handle) => handle.update_if(work),
            Self::Over(handle) => handle.update_if(work),
        }
    }

    /// For what belongs to the program and not to a window.
    pub fn app(&self) -> Option<&AppHandle<Main>> {
        match self {
            Self::App(handle) => Some(handle),
            Self::Over(_) => None,
        }
    }
}

impl Main {
    /// Once the settings are there: this install's number, and the start of the
    /// program. Nothing is counted by debug builds and headless runs.
    pub fn count_launch(&mut self) {
        if cfg!(debug_assertions) || rune::is_headless() || !self.usage.is_silent() {
            return;
        }
        let Some(known) = self.config.as_ref().map(|config| config.install_id.clone().filter(|id| !id.is_empty()))
        else {
            return;
        };
        let new = known.is_none();
        let Some(id) = known.or_else(|| new_install().ok()) else { return };
        self.usage = Counter::new(&id, env!("CARGO_PKG_VERSION"));
        if new {
            self.change_config(|config| config.install_id = Some(id));
            self.usage.count("firstLaunch", Outcome::Begun, None);
        }
        self.usage.count("launch", Outcome::Begun, None);
    }

    /// Once, when the program starts for real.
    pub fn start(&mut self, handle: AppHandle<Main>, overlay: plugins::Surface) {
        self.handle = Some(Handle::App(handle));
        self.welcome.asks =
            !rune::is_headless() || std::env::var_os("SCTOOLBOX_LIVE").is_some_and(|live| live == "new");
        // Also reads the settings; the home page waits for them.
        self.scan();
        self.start_plugins(overlay);
    }

    /// Does `work` on a thread of its own, then `done` with its result here.
    pub fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut Main, T, &mut Tx) + Send + 'static,
    ) {
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let jobs = self.jobs.clone();
        jobs.fetch_add(1, Relaxed);
        std::thread::spawn(move || {
            let result = work();
            handle.update(move |app, tx| {
                done(app, result, tx);
                jobs.fetch_sub(1, Relaxed);
            });
        });
    }

    /// Changes the settings, here and on disk.
    pub fn change_config(&mut self, change: impl FnOnce(&mut Settings)) {
        let Some(config) = &mut self.config else { return };
        change(config);
        // Pictures and tests have made-up settings.
        if self.handle.is_none() {
            return;
        }
        let saved = settings::folder().context("no folder").and_then(|folder| config.save(&folder));
        if let Err(error) = saved {
            tracing::error!("settings not saved: {error:#}");
        }
    }

    pub fn internal_dns(&self) -> bool {
        self.config.as_ref().is_some_and(|config| config.internal_dns)
    }

    /// In the system's file manager.
    pub fn show_folder(&mut self, folder: &Path, tx: &mut Tx) {
        if let Err(error) = tx.open_path(folder) {
            self.notice = Some(t::downloads::open_folder_failed(error.to_string()));
        }
    }

    pub fn open(&mut self, tab: Tab) {
        self.last_tab = std::mem::replace(&mut self.tab, tab);
        self.notice = None;
        if tab == Tab::About {
            self.load_usage();
            self.load_avatar();
        }
        if tab == Tab::Settings {
            self.measure_cache();
        }
    }
}

/// What a page is drawn with: the theme, and the layer its menus and dialogs
/// go to.
pub struct Page {
    pub k: &'static Kit,
    pub layer: Vec<El>,
    /// The whole window, for dialogs.
    pub window: (f32, f32),
    /// Milliseconds since 1970.
    pub now: i64,
    /// When something on the page changes by itself next.
    pub wake: Option<i64>,
    /// The system asks for less movement.
    pub calm: bool,
}

impl Page {
    pub fn wake_at(&mut self, time: Option<i64>) {
        self.wake = self.wake.into_iter().chain(time).min();
    }
}

impl Main {
    /// Looks for installations again.
    pub fn scan(&mut self) {
        self.find_games();
    }
}

/// The first call looks for the nearest host: not for the window's thread.
pub fn connect(api: &OnceLock<Api>, internal_dns: bool) -> &Api {
    api.get_or_init(|| {
        let mut api = Api::new(Hosts::default(), internal_dns);
        api.discover_hosts();
        api
    })
}

/// The settings, with the Flutter app's taken over the first time.
pub fn load_config() -> Option<Settings> {
    let load = || -> Result<Settings> {
        let folder = settings::folder().context("no folder for this user's data")?;
        let (mut settings, _) = Settings::load(&folder)?;
        if !settings.old_settings_imported {
            let mut taken = settings.clone();
            match taken.import_old(settings::old_box().as_deref()) {
                Ok(used) => {
                    tracing::info!(?used, "settings taken over");
                    settings = taken;
                    settings.save(&folder)?;
                }
                // Tried again at the next start; nothing else waits for it.
                Err(error) => tracing::error!("the old version's settings: {error:#}"),
            }
        }
        Ok(settings)
    };
    load().inspect_err(|error| tracing::error!("settings not read: {error:#}")).ok()
}
