//! The plugins page: what is installed, and the way to more. Everything
//! outside the program's core is a plugin: TypeScript from the plugins
//! repository, run by `sctoolbox-plugins` and drawn here with our own
//! components.

pub mod choose;
mod cover;
pub mod demo;
mod dialogs;
mod draw;
mod fetch;
mod film;
mod host;
mod hosts;
mod list;
mod localization;
mod look;
mod overlay;
mod photos;
mod picture;
mod pins;
mod reader;
mod sense;
mod server;
mod slider;
mod stage;
mod telemetry;
mod texts;
mod tune;
mod view;
mod voice;
mod window;

pub use dialogs::dialog as questions;
pub use dialogs::unsaved_question;
pub use list::{catalogue, page};
pub use overlay::{Surface, add as add_overlay};
pub use pins::{DIM, ask as pin_question, beside, on_home, rail};
pub use server::ask as server_question;
pub use telemetry::{about as telemetry_about, ask as telemetry_question};
pub use window::{Way, dialog, full};

use crate::state::{Main, Tab};
use rune::{TextEdit, Tx};
use sctoolbox_plugins::catalogue::{Catalogue, FetchError};
use sctoolbox_plugins::download::Progress;
use sctoolbox_plugins::manifest::Misfit;
use sctoolbox_plugins::package::{Package, Refusal};
use sctoolbox_plugins::store::{InstallError, Item, Offer, Problem};
use sctoolbox_plugins::{Channel, Plugins as Store};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::widgets::Menus;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct Plugins {
    /// `None` until the packages were read.
    store: Option<Store>,
    told: Arc<Mutex<host::Told>>,
    /// The store's list when it changed last.
    items: Vec<Item>,
    developer: bool,
    /// The one shown, and the only one there is in a beta.
    channel: Channel,
    only: Option<Channel>,
    catalogues: HashMap<Channel, Fetched>,
    search: TextEdit,
    covers: cover::Covers,
    /// What is being downloaded or installed, and how far it is.
    busy: BTreeMap<String, Arc<Progress>>,
    dialog: Option<Ask>,
    /// What waits for a yes, one after the other, and behind any other dialog.
    offers: VecDeque<Offered>,
    /// Pages that would lose what the user changed, and what would do that. Each
    /// is asked about, whatever other dialog there is.
    unsaved: VecDeque<(String, Leave)>,
    menus: Menus,
    /// Of what `<audio>` plays.
    level: tune::Level,
    no_menu: rune_kit::MenuState,
    /// The menu of the page, and of each plugin in the list.
    list_menu: rune_kit::MenuState,
    card_menus: HashMap<String, rune_kit::MenuState>,
    no_select: rune_kit::SelectState,
    /// What their pages show of the user's files.
    photos: photos::Shelves,
    /// The plugins with an open page.
    open: HashMap<String, window::Open>,
    /// The one whose full page is in the main window. It goes on while another
    /// page is shown.
    full: Option<String>,
    /// The one that the user asked for last.
    entered: String,
    /// The one in a dialog over whatever page there is.
    over: Option<String>,
    /// The main window isn't the one in use.
    away: bool,
    /// It is out of sight.
    hidden: bool,
    /// Somebody wants to know how far a video is.
    clock: film::Clock,
    /// The one whose window is drawn in place of the main one, for pictures.
    shown: Option<String>,
    /// The ones in the navigation, from the top.
    pins: Vec<String>,
    pin_list: rune_kit::SortableState,
    /// The menu of one of them, and where it was asked for.
    pin_menu: Option<(String, f32, f32)>,
    /// The full page beside the navigation, not in place of it.
    beside: bool,
    /// Where the user was before a full page.
    from: Tab,
    /// `None` until the packages were read, and in pictures.
    telemetry: Option<sctoolbox_telemetry::Service>,
    telemetry_watch: Option<sctoolbox_telemetry::Guard>,
    /// For the window of the overlays: what of it is to be seen.
    seen: overlay::Seen,
    /// What came with the app and was removed.
    removed: Vec<Arc<Package>>,
    choice: choose::Choice,
}

enum Fetched {
    Loading,
    Ready(Arc<Catalogue>),
    Failed(String),
}

enum Offered {
    /// What a package may do, before it is installed; and whether the user says
    /// that they know what it means when its source is closed.
    One(Box<Offer>, bool),
    /// The same for all that the user chose at once.
    Several(Vec<Offer>, bool),
}

/// What is to happen once a page with unsaved changes may go.
pub enum Leave {
    /// Back to where the user was before, for a page with its own title bar.
    Close(Option<Tab>),
    /// Its place is for another.
    Show(String, Way),
    Install(Box<Offer>),
    Quit,
    TurnOff,
    Remove,
    Unpin,
    /// The list of plugins with what is open.
    Serving,
    /// The guide goes on with what was chosen.
    Choose,
    /// This installer ends the program.
    Update(PathBuf),
}

enum Ask {
    /// The installed package asks for more than was agreed to.
    Consent(String),
    Settings(String),
    Remove(String),
    /// It was to be opened from where it has a place, and is turned off or not
    /// there.
    Missing(String, Way),
    /// It asks for a place in the navigation, and waits for the answer: none is
    /// a no.
    Pin(String, std::sync::mpsc::Sender<bool>),
    /// Whether plugins may read the game's telemetry.
    Telemetry(Box<telemetry::Question>),
    /// Its page for phones: to turn on, to pair, to look after.
    Server(String, server::Open),
}

impl Plugins {
    /// What nobody chose a channel for follows.
    fn usual_channel(&self) -> Channel {
        self.only.unwrap_or_default()
    }

    fn opened(&mut self, store: Store) {
        self.store = Some(store);
        self.reload();
    }

    fn reload(&mut self) {
        let Some(store) = &self.store else { return };
        self.items = store.list();
        self.developer = store.developer();
        self.pins = store.pins();
        self.removed = store.removed();
    }

    fn item(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|item| item.id == id)
    }
}

/// For the user; the details go to the log.
fn explain(error: &InstallError) -> String {
    tracing::warn!("plugin: {error}");
    match error {
        InstallError::Fetch(FetchError::Offline(_)) => t::plugins::offline().into(),
        InstallError::Fetch(FetchError::Expired) => t::plugins::list_expired().into(),
        InstallError::Fetch(FetchError::Refused(_)) => t::plugins::list_refused().into(),
        InstallError::Fetch(FetchError::Cancelled) => t::plugins::cancelled().into(),
        InstallError::Package(error) if matches!(error.refusal, Refusal::UnknownKey | Refusal::BadSignature) => {
            t::plugins::package_refused().into()
        }
        InstallError::Package(error) => {
            let detail = error.to_string();
            t::plugins::package_bad(&detail)
        }
        InstallError::NotListed => t::plugins::not_listed().into(),
        InstallError::Older => t::plugins::older().into(),
        InstallError::Misfit(misfit) => unfit(*misfit).into(),
        InstallError::Disk(error) | InstallError::Fetch(FetchError::Disk(error)) => {
            let error = error.to_string();
            t::plugins::not_saved(&error)
        }
    }
}

fn unfit(misfit: Misfit) -> &'static str {
    match misfit {
        Misfit::AppTooOld(_) => t::plugins::app_too_old(),
        Misfit::PluginTooOld(_) => t::plugins::plugin_too_old(),
    }
}

fn channel_name(channel: Channel) -> &'static str {
    match channel {
        Channel::Stable => t::plugins::stable(),
        Channel::Beta => t::plugins::beta(),
        Channel::Dev => t::plugins::dev(),
    }
}

impl Main {
    /// Fetches the lists of the channels in use; updates come from there too.
    fn refresh_catalogues(&mut self) {
        self.refresh_used(false);
    }

    fn refresh_used(&mut self, asked: bool) {
        let used: BTreeSet<Channel> = (self.plugins.items.iter().map(|item| item.channel))
            .chain([self.plugins.channel])
            .filter(|channel| *channel != Channel::Dev)
            .collect();
        used.into_iter().for_each(|channel| self.refresh_catalogue(channel, asked));
    }

    /// `asked`: the user did, and is told when it fails.
    fn refresh_catalogue(&mut self, channel: Channel, asked: bool) {
        let Some(store) = self.plugins.store.clone() else { return };
        if !matches!(self.plugins.catalogues.get(&channel), Some(Fetched::Ready(_))) {
            self.plugins.catalogues.insert(channel, Fetched::Loading);
        }
        self.run(
            move || store.refresh(channel),
            move |app, result, tx| {
                let fetched = match result {
                    Ok(catalogue) => Fetched::Ready(catalogue),
                    Err(error) => {
                        let why = explain(&error);
                        if asked && app.tab == Tab::Plugins {
                            app.notice = Some(why.clone());
                        }
                        Fetched::Failed(why)
                    }
                };
                app.plugins.catalogues.insert(channel, fetched);
                let shown = app.tab == Tab::Catalogue && app.plugins.channel == channel;
                if shown || (app.tab == Tab::Guide && channel == app.plugins.usual_channel()) {
                    app.load_offered_covers(channel, tx);
                }
            },
        );
    }

    /// What the page's menu offers: what is in development is read again, and
    /// what there is to update.
    fn refresh_plugins(&mut self) {
        self.refresh_dev();
        self.refresh_used(true);
    }

    fn refresh_dev(&mut self) {
        let Some(store) = self.plugins.store.clone().filter(Store::developer) else { return };
        self.run(
            move || store.refresh_dev(),
            |app, result, tx| match result {
                // Their pages ran what was there before.
                Ok(ids) => {
                    app.plugins.reload();
                    app.load_covers(tx);
                    let open = ids.iter().filter(|id| app.plugins.open.contains_key(*id));
                    open.cloned().collect::<Vec<_>>().iter().for_each(|id| app.open_plugin(id, tx));
                }
                Err(error) => app.notice = Some(explain(&InstallError::Disk(error))),
            },
        );
    }

    pub fn developer(&self) -> bool {
        self.plugins.developer
    }

    /// Where plugins in development are.
    pub fn dev_folder(&self) -> Option<std::path::PathBuf> {
        self.plugins.store.as_ref().map(Store::dev_folder)
    }

    pub fn switch_developer(&mut self) {
        let on = !self.plugins.developer;
        self.change_plugins(move |store| store.set_developer(on));
    }

    pub fn open_dev_folder(&mut self, tx: &mut Tx) {
        if let Some(folder) = self.dev_folder() {
            self.show_folder(&folder, tx);
        }
    }

    /// The plugin from where it has a place. What keeps it from running comes
    /// first: it is offered again, turned on or agreed to.
    pub fn enter_plugin(&mut self, id: &str, way: Way, tx: &mut Tx) {
        let Some(item) = self.plugins.item(id) else {
            self.plugins.dialog = Some(Ask::Missing(id.into(), way));
            return;
        };
        match &item.problem {
            _ if !item.enabled => self.plugins.dialog = Some(Ask::Missing(id.into(), way)),
            None => self.show_plugin(id, way, tx),
            Some(Problem::NeedsConsent) => self.plugins.dialog = Some(Ask::Consent(id.into())),
            Some(problem) => self.notice = Some(list::trouble(problem)),
        }
    }

    /// Takes it back or turns it on, and opens what was asked for.
    fn bring_back(&mut self, id: String, way: Way) {
        let Some(store) = self.plugins.store.clone() else { return };
        let (own, there) = (id.clone(), self.plugins.item(&id).is_some());
        self.run(
            move || if there { store.set_enabled(&own, true) } else { store.restore(&own) },
            move |app, result, tx| match result {
                Ok(()) => {
                    app.plugins.reload();
                    app.load_covers(tx);
                    app.enter_plugin(&id, way, tx);
                }
                Err(error) => app.notice = Some(explain(&InstallError::Disk(error))),
            },
        );
    }

    fn browse(&mut self, channel: Channel, tx: &mut Tx) {
        if self.tab != Tab::Catalogue {
            self.open(Tab::Catalogue);
        }
        self.plugins.channel = channel;
        self.load_offered_covers(channel, tx);
        if !matches!(self.plugins.catalogues.get(&channel), Some(Fetched::Ready(_) | Fetched::Loading)) {
            self.refresh_catalogue(channel, false);
        }
    }

    /// Downloads and checks a package, then shows what it may do. An update
    /// that asks for nothing new goes in at once.
    fn get_plugin(&mut self, id: &str, channel: Channel) {
        let Some(store) = self.plugins.store.clone() else { return };
        if self.plugins.busy.contains_key(id) {
            return;
        }
        let progress = Arc::<Progress>::default();
        self.plugins.busy.insert(id.into(), progress.clone());
        self.watch_download(&progress);
        let (id, wanted) = (id.to_string(), id.to_string());
        self.run(
            move || store.offer(&wanted, channel, &progress),
            move |app, result, tx| {
                app.plugins.busy.remove(&id);
                match result {
                    Ok(offer) if offer.asks() || offer.is_downgrade() => {
                        app.plugins.offers.push_back(Offered::One(Box::new(offer), false));
                    }
                    Ok(offer) => app.install_plugin(offer, tx),
                    Err(InstallError::Fetch(FetchError::Cancelled)) => {}
                    Err(error) => app.notice = Some(explain(&error)),
                }
            },
        );
    }

    /// The user agreed to what the package may do, and to its version. Its page
    /// starts anew.
    fn install_plugin(&mut self, offer: Offer, tx: &mut Tx) {
        let id = offer.package.manifest.id.clone();
        self.leaves(&id, Leave::Install(Box::new(offer)), tx);
    }

    fn install_now(&mut self, offer: Offer) {
        let Some(store) = self.plugins.store.clone() else { return };
        let id = offer.package.manifest.id.clone();
        self.plugins.busy.insert(id.clone(), Arc::default());
        self.run(
            move || store.install(offer, true),
            move |app, result, tx| {
                app.plugins.busy.remove(&id);
                if let Err(error) = result {
                    app.notice = Some(explain(&error));
                } else if app.plugins.open.contains_key(&id) {
                    // Its page ran the old version.
                    app.open_plugin(&id, tx);
                }
            },
        );
    }

    /// Something short on the store: files are small, still not for the
    /// window's thread.
    fn change_plugins(&self, change: impl FnOnce(&Store) -> std::io::Result<()> + Send + 'static) {
        let Some(store) = self.plugins.store.clone() else { return };
        self.run(
            move || change(&store),
            |app, result, _| {
                if let Err(error) = result {
                    app.notice = Some(explain(&InstallError::Disk(error)));
                    // What was shown ahead of the disk.
                    app.plugins.pins = app.plugins.store.as_ref().map(Store::pins).unwrap_or_default();
                }
            },
        );
    }
}
