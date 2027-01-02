//! The localization dialog over the home page: what it knows and does.
//! [`view`] draws it, [`advanced`] is the page for texts by class.

pub mod advanced;
pub mod demo;
mod order;
mod view;

pub use view::{dialog, title, waiting};

use crate::state::{Main, connect, load_config};
use crate::wine::Wine;
use anyhow::{Context, Result};
use rune::{FileDialogOptions, Tx};
use sctoolbox_core::api::{Api, ExtensionInfo, InputMethodInfo};
use sctoolbox_core::install;
use sctoolbox_core::localization::target::{Change, NotWritten};
use sctoolbox_core::localization::{
    self as core, Channel, Content, Installation, Installed, Language, Status, Version, extension_updates,
};
use sctoolbox_core::settings::{self, Settings};
use sctoolbox_core::usage::Outcome;
use sctoolbox_elevate::{Elevator, FileChange, Operation, Run};
use sctoolbox_ui::i18n::t;
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[derive(Default)]
pub struct Localization {
    pub open: bool,
    language: Language,
    status: Option<Status>,
    offer: Offer,
    extensions: Vec<ExtensionInfo>,
    input_method: Option<InputMethodInfo>,
    /// USER.cfg asks for another language.
    overridden: bool,
    /// What is being installed: a version's name, or nothing for a file.
    working: Option<String>,
    options: Options,
    /// Its install options are open.
    chosen: Option<Version>,
    custom: Option<Custom>,
    pub advanced: Option<advanced::Page>,
    /// The texts by class while they are installed, to come back to.
    kept: Option<advanced::Page>,
    order: Option<order::Order>,
    problem: Option<String>,
    for_input_method: ForInputMethod,
    /// Counts loads, to drop answers nobody waits for any more.
    loads: u64,
}

#[derive(Default)]
enum Offer {
    #[default]
    Loading,
    Failed(String),
    Ready(Vec<Version>),
}

/// Opened to get the input method, which is a switch of every install.
#[derive(Default, PartialEq, Eq)]
enum ForInputMethod {
    #[default]
    No,
    /// Opens the options of what is installed when they are loaded.
    Offer,
    /// Goes on to the input method if it is there when the dialog closes.
    Return,
}

/// The switches under every install.
#[derive(Clone, Default)]
struct Options {
    input_method: bool,
    vehicles: bool,
    with_extensions: bool,
    /// Files.
    extensions: BTreeSet<String>,
}

/// A file the player picked.
struct Custom {
    text: Arc<str>,
    lines: Vec<String>,
    /// For the page of classes, not to install as it is.
    for_classes: bool,
}

enum Source {
    Published(String),
    Custom(Arc<str>),
    Classes { text: String, version: Option<String> },
}

impl Source {
    /// The published version it is, for the ring beside it.
    fn name(&self) -> &str {
        match self {
            Source::Published(name) => name,
            Source::Custom(_) | Source::Classes { .. } => "",
        }
    }

    fn text(&self, api: &OnceLock<Api>, internal_dns: bool) -> Result<String> {
        match self {
            Source::Published(name) => connect(api, internal_dns).translation(name, &cache()?, |_, _| ()),
            Source::Custom(text) => Ok(text.to_string()),
            Source::Classes { text, .. } => Ok(text.clone()),
        }
    }
}

struct Loaded {
    status: Result<Status>,
    overridden: bool,
    offer: Result<Vec<Version>>,
    extensions: Vec<ExtensionInfo>,
    input_method: Option<InputMethodInfo>,
}

/// Downloads that can be used again.
pub fn cache() -> Result<PathBuf> {
    Ok(settings::folder().context("no folder for this user's data")?.join("localization"))
}

/// What is installed. An installed input method follows the `published` one.
pub fn follow_input_method(
    installation: &Installation,
    api: &Api,
    published: Option<&InputMethodInfo>,
) -> Result<Status> {
    let status = installation.status()?;
    let newer = |info: &&InputMethodInfo| status.input_method.as_ref().is_some_and(|old| *old != info.version);
    let Some(info) = published.filter(newer) else { return Ok(status) };
    let update = || installation.update_input_method(&api.input_method_table(info, &cache()?)?);
    match update() {
        Ok(_) => installation.status(),
        Err(error) => {
            tracing::warn!("input method not updated: {error:#}");
            Ok(status)
        }
    }
}

/// Brings the input method up to date, and returns what to tell the player
/// about it and about newer extensions.
fn additions(installation: &Installation, api: &Api) -> Result<Vec<(&'static str, String, String)>> {
    let status = installation.status()?;
    let mut news = Vec::new();
    if status.input_method.is_some() {
        let published = api.input_method(installation.language())?;
        let now = follow_input_method(installation, api, published.as_ref())?.input_method;
        if let Some(version) = now.filter(|version| Some(version) != status.input_method.as_ref()) {
            news.push(("input-method", t::news::input_method().into(), t::news::input_method_to(version)));
        }
    }
    if !status.extensions.is_empty() {
        let body = newer_extensions(&status, &api.extensions(installation.language())?);
        news.extend(body.map(|body| ("extensions", t::news::extensions().into(), body)));
    }
    Ok(news)
}

/// What to tell the player about newer ones, if there are any.
fn newer_extensions(status: &Status, published: &[ExtensionInfo]) -> Option<String> {
    let newer = extension_updates(status, published.iter().map(|info| (info.file.as_str(), info.version.as_str())));
    let name = |file: &str| {
        let info = published.iter().find(|info| info.file == file);
        info.map_or(file, ExtensionInfo::name).to_owned()
    };
    match newer.as_slice() {
        [] => None,
        [one] => Some(t::news::extension(name(&one.file), &one.new)),
        all => {
            let names: Vec<_> = all.iter().map(|one| format!("{} ({})", name(&one.file), one.new)).collect();
            Some(t::news::extension_list(all.len(), names.join(t::common::list())))
        }
    }
}

/// Once more as administrator if the system denied it; asks the player.
pub fn with_rights(elevator: &impl Run, game: &Path, result: Result<()>) -> Result<()> {
    let Err(error) = result else { return Ok(()) };
    let failed = error.downcast_ref::<NotWritten>().filter(|failed| sctoolbox_elevate::rights_may_help(failed.kind));
    let Some(failed) = failed else { return Err(error) };
    let below = |path: &Path| path.strip_prefix(game).ok()?.to_str().map(str::to_owned);
    let changes = failed.changes.iter().map(|change| {
        Some(match change {
            Change::Write { path, text } => FileChange::Write { path: below(path)?, text: text.clone() },
            Change::Remove { path } => FileChange::Remove { path: below(path)? },
        })
    });
    let Some(changes) = changes.collect() else { return Err(error) };
    elevate(elevator, Operation::ChangeGameFiles { game: game.to_owned(), changes }, error)
}

/// Does as administrator what failed with `error`.
pub fn elevate(elevator: &impl Run, operation: Operation, error: anyhow::Error) -> Result<()> {
    match elevator.run(&[operation]) {
        Ok(_) => Ok(()),
        // No helper, or the player said no: what failed first is the news.
        Err(sctoolbox_elevate::Error::Unavailable | sctoolbox_elevate::Error::Cancelled) => Err(error),
        Err(failed) => Err(failed.into()),
    }
}

/// What to tell the player.
pub fn explain(error: &anyhow::Error) -> String {
    match error.downcast_ref::<NotWritten>() {
        Some(failed) if failed.kind == ErrorKind::PermissionDenied => {
            t::localization::no_permission(failed.path.display())
        }
        Some(failed) => t::downloads::write_failed(failed.path.display(), &failed.reason),
        None => format!("{error:#}"),
    }
}

impl Main {
    /// Looks for installations again, then for newer localizations.
    pub fn find_games(&mut self) {
        if self.handle.is_none() {
            return;
        }
        if self.scanning {
            // What was chosen meanwhile is not in this one.
            self.scan_again = true;
            return;
        }
        self.scanning = true;
        let known = self.config.clone();
        let work = move || {
            let config = known.or_else(load_config);
            let set = config.clone().unwrap_or_default();
            let wine = Wine::find(&set);
            let games = install::find_installed(set.game_folder.as_deref(), &wine.place, &install::channels());
            (config, wine, games)
        };
        self.run(work, |app, (config, wine, games), _| {
            app.scanning = false;
            app.wine = wine;
            // Read the first time; what was changed meanwhile stays.
            if app.config.is_none()
                && let Some(config) = config
            {
                app.localization.language = config.localization.language;
                app.config = Some(config);
                app.count_launch();
            }
            match games {
                Ok(games) => app.installs = games.iter().map(|game| game.to_string_lossy().into_owned()).collect(),
                Err(error) => {
                    app.usage.count("error_launchLogs", Outcome::Begun, None);
                    app.notice = Some(format!("{error:#}"));
                }
            }
            if !app.installs.contains(&app.install) {
                app.install = app.installs.first().cloned().unwrap_or_default();
            }
            app.proceed();
            if std::mem::take(&mut app.scan_again) {
                app.find_games();
            }
        });
    }

    /// The server's state every ten minutes, and every half hour what is new
    /// with the localizations.
    pub fn look_regularly(&self) {
        let Some(handle) = self.handle.clone().filter(|_| !rune::is_headless()) else { return };
        std::thread::spawn(move || {
            for turn in (1..=3u32).cycle() {
                std::thread::sleep(Duration::from_secs(600));
                handle.update(move |app, _| {
                    app.load_server_status();
                    if turn == 3 {
                        app.check_localizations();
                    }
                });
            }
        });
    }

    /// Puts the channel a newer localization is out for on the home page, and
    /// says what is new. The installation in use also gets a newer input
    /// method.
    pub fn check_localizations(&mut self) {
        let (installs, install, language) = (self.installs.clone(), self.install.clone(), self.localization.language);
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let work = move || {
            let api = connect(&api, dns);
            let lists = Language::ALL.map(|language| (language, OnceLock::new()));
            let outdated = |game: &&String| {
                lists.iter().any(|(language, list)| {
                    let Ok(status) = Installation::new(game.as_str(), *language).status() else { return false };
                    // Most players have one language: only its list is loaded.
                    let relevant = status.enabled && matches!(status.installed, Installed::Version(_));
                    relevant && status.is_outdated(list.get_or_init(|| api.translations(*language).unwrap_or_default()))
                })
            };
            let channel = |game: &String| Some(Path::new(game).file_name()?.to_string_lossy().to_uppercase());
            let news = if install.is_empty() {
                Vec::new()
            } else {
                additions(&Installation::new(install, language), api).unwrap_or_else(|error| {
                    tracing::warn!("no look at what was added to the localization: {error:#}");
                    Vec::new()
                })
            };
            (installs.iter().find(outdated).and_then(channel), news)
        };
        self.run(work, |app, (channel, mut news), _| {
            if let Some(channel) = &channel {
                let title = t::news::localization().to_owned();
                news.insert(0, ("version", title, t::news::localization_in(channel)));
            }
            app.home.localization_update_channel = channel;
            app.tell_news(news);
        });
    }

    pub fn open_localization(&mut self) {
        if self.install.is_empty() {
            // The launcher can have another language all the same.
            self.open_launcher();
            return;
        }
        self.localization.open = true;
        self.localization.problem = None;
        self.localization.for_input_method = ForInputMethod::No;
        self.load_localization();
    }

    fn close_localization(&mut self) {
        let page = &mut self.localization;
        if page.working.is_some() {
            return;
        }
        page.open = false;
        let wanted = std::mem::take(&mut page.for_input_method) != ForInputMethod::No;
        if wanted && page.status.as_ref().is_some_and(|status| status.input_method.is_some()) {
            self.open_input_method();
        }
    }

    pub fn installation(&self) -> Installation {
        Installation::new(self.install.as_str(), self.localization.language)
    }

    fn load_localization(&mut self) {
        // Headless runs keep what they show.
        if self.handle.is_none() {
            return;
        }
        let page = &mut self.localization;
        page.loads += 1;
        page.status = None;
        page.offer = Offer::Loading;
        let (load, language, api) = (page.loads, page.language, self.api.clone());
        let (installation, dns, channel) =
            (self.installation(), self.internal_dns(), Channel::of(Path::new(&self.install)));
        let work = move || {
            let api = connect(&api, dns);
            let input_method = api.input_method(language).unwrap_or_else(|error| {
                tracing::warn!("no input method: {error:#}");
                None
            });
            let status = follow_input_method(&installation, api, input_method.as_ref());
            Loaded {
                status,
                overridden: installation.is_overridden().unwrap_or_default(),
                offer: api.translations(language).map(|all| core::offered(&all, channel)),
                extensions: api.extensions(language).unwrap_or_default(),
                input_method,
            }
        };
        self.run(work, move |app, loaded, _| {
            if app.localization.loads == load {
                app.localization.show(loaded);
                app.localization.offer_input_method(app.config.as_ref());
            }
        });
    }

    fn choose_language(&mut self, language: Language) {
        self.localization.language = language;
        self.change_config(|config| config.localization.language = language);
        self.load_localization();
    }

    /// Changes the game's folder on a thread of its own, then looks at it
    /// again. `change` may return something to tell the player.
    fn change_game(
        &mut self,
        working: String,
        change: impl FnOnce(&Installation) -> Result<Option<String>> + Send + 'static,
    ) {
        if self.localization.working.is_some() || self.handle.is_none() {
            return;
        }
        self.localization.working = Some(working);
        self.localization.problem = None;
        let installation = self.installation();
        self.run(
            move || change(&installation),
            |app, result, _| {
                app.localization.working = None;
                match result {
                    Ok(note) => {
                        app.localization.problem = note;
                        app.localization.kept = None;
                    }
                    Err(error) => app.installation_failed(&error),
                }
                app.load_localization();
                app.check_localizations();
            },
        );
    }

    /// Says why, where the player was.
    fn installation_failed(&mut self, error: &anyhow::Error) {
        tracing::error!("localization: {error:#}");
        let (page, problem) = (&mut self.localization, Some(explain(error)));
        page.advanced = page.kept.take();
        if page.advanced.is_some() { self.notice = problem } else { page.problem = problem }
    }

    fn switch_localization(&mut self) {
        let enabled = self.localization.status.as_ref().is_some_and(|status| status.enabled);
        self.change_game(String::new(), move |installation| {
            with_rights(&Elevator::default(), &installation.game, installation.set_enabled(!enabled)).map(|()| None)
        });
    }

    fn uninstall_localization(&mut self) {
        self.change_game(String::new(), |installation| {
            with_rights(&Elevator::default(), &installation.game, installation.uninstall()).map(|()| None)
        });
    }

    fn clear_override(&mut self) {
        self.localization.overridden = false;
        self.change_game(String::new(), |installation| {
            with_rights(&Elevator::default(), &installation.game, installation.clear_override()).map(|()| None)
        });
    }

    fn install_localization(&mut self, source: Source) {
        let page = &self.localization;
        let options = page.options.clone();
        let chosen = |info: &&ExtensionInfo| options.with_extensions && options.extensions.contains(&info.file);
        let extensions: Vec<ExtensionInfo> = page.extensions.iter().filter(chosen).cloned().collect();
        let input_method = page.input_method.clone().filter(|_| options.input_method);
        let order = self.config.as_ref().map(|config| config.localization.vehicle_order.clone());
        let order = order.filter(|_| options.vehicles).unwrap_or_default();
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let picked: Vec<String> = extensions.iter().map(|info| info.file.clone()).collect();
        self.change_config(|config| {
            config.localization.number_vehicles = options.vehicles;
            config.localization.extensions = picked;
        });
        let (usage, label) = (self.usage.clone(), source.name().to_owned());
        let key = match &source {
            Source::Classes { .. } => "advanced_localization_apply",
            Source::Published(_) | Source::Custom(_) => "install_localization",
        };
        let install = move |installation: &Installation| {
            let text = source.text(&api, dns)?;
            let (api, cache) = (connect(&api, dns), cache()?);
            let advanced = matches!(source, Source::Classes { .. });
            let version = match source {
                Source::Published(name) => Some(name),
                Source::Custom(_) => None,
                Source::Classes { version, .. } => version,
            };
            let text = if order.is_empty() { text } else { core::number_vehicles(&text, &order) };
            // The translation is worth having without what can't be loaded.
            let mut missing = Vec::new();
            let mut loaded = Vec::new();
            for info in &extensions {
                match api.extension(info, &cache) {
                    Ok(extension) => loaded.push(extension),
                    Err(error) => missing.push(format!("{}: {error:#}", info.name())),
                }
            }
            let input_method = input_method.and_then(|info| {
                let table = api.input_method_table(&info, &cache);
                table.map_err(|error| missing.push(format!("{}: {error:#}", info.file))).ok()
            });
            let content = Content { text, version, advanced, input_method, extensions: loaded };
            with_rights(&Elevator::default(), &installation.game, installation.install(&content))?;
            let missing = missing.join("\n");
            let note = || t::localization::installed_without(&missing);
            Ok((!missing.is_empty()).then(note))
        };
        self.change_game(label.clone(), move |installation| usage.around(key, Some(&label), || install(installation)));
    }

    fn pick_file(&mut self, tx: &mut Tx, for_classes: bool) {
        let options =
            FileDialogOptions { title: t::localization::choose_file().into(), ..FileDialogOptions::default() };
        tx.open_file(options.filter("ini", &["ini"]), move |app: &mut Main, answer, _| match answer {
            Ok(Some(path)) => app.read_file(path, for_classes),
            Ok(None) => {}
            Err(error) => app.localization.problem = Some(error.to_string()),
        });
    }

    fn read_file(&mut self, path: PathBuf, for_classes: bool) {
        self.run(
            move || core::custom_text(&path).and_then(|text| text.context("the file is gone")),
            move |app, text, _| match text {
                Ok(text) => app.localization.show_custom(&text, for_classes, app.config.as_ref()),
                Err(error) => app.localization.problem = Some(format!("{error:#}")),
            },
        );
    }
}

impl Localization {
    fn show(&mut self, loaded: Loaded) {
        match loaded.status {
            Ok(status) => self.status = Some(status),
            Err(error) => {
                self.status = Some(Status::default());
                self.problem = Some(format!("{error:#}"));
            }
        }
        self.overridden = loaded.overridden;
        self.offer = loaded.offer.map_or_else(|error| Offer::Failed(format!("{error:#}")), Offer::Ready);
        self.extensions = loaded.extensions;
        self.input_method = loaded.input_method;
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// For a dialog that was just opened.
    pub fn get_input_method(&mut self) {
        self.for_input_method = ForInputMethod::Offer;
    }

    /// The options of the installed version, where the input method is on: it
    /// comes with installing that once more.
    fn offer_input_method(&mut self, config: Option<&Settings>) {
        if self.for_input_method != ForInputMethod::Offer {
            return;
        }
        self.for_input_method = ForInputMethod::Return;
        let (Some(Status { installed: Installed::Version(name), .. }), Offer::Ready(versions)) =
            (&self.status, &self.offer)
        else {
            return;
        };
        self.chosen = versions.iter().find(|version| version.name == *name && version.enable).cloned();
        self.reset_options(config);
    }

    /// As at the last install.
    fn reset_options(&mut self, config: Option<&Settings>) {
        let last = config.map(|config| config.localization.clone()).unwrap_or_default();
        let offered = |file: &String| self.extensions.iter().any(|info| info.file == *file);
        let extensions: BTreeSet<String> = last.extensions.into_iter().filter(offered).collect();
        self.options = Options {
            input_method: self.input_method.is_some(),
            vehicles: last.number_vehicles,
            with_extensions: !extensions.is_empty(),
            extensions,
        };
    }

    fn show_custom(&mut self, text: &str, for_classes: bool, config: Option<&Settings>) {
        self.reset_options(config);
        let lines = text.lines().map(str::to_owned).collect();
        self.custom = Some(Custom { text: text.into(), lines, for_classes });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sctoolbox_elevate::{Done, Error};
    use std::cell::RefCell;

    struct Helper(RefCell<Vec<Operation>>, fn() -> Result<Vec<Done>, Error>);

    impl Run for Helper {
        fn run(&self, operations: &[Operation]) -> Result<Vec<Done>, Error> {
            self.0.borrow_mut().extend_from_slice(operations);
            self.1()
        }
    }

    fn failed(kind: ErrorKind) -> anyhow::Error {
        let game = Path::new("/game/LIVE");
        let changes = vec![
            Change::Write { path: game.join("user.cfg"), text: "a".into() },
            Change::Remove { path: game.join("data/system.cfg") },
        ];
        NotWritten { path: game.join("user.cfg"), kind, reason: String::new(), changes }.into()
    }

    #[test]
    fn newer_extensions_are_named() {
        let published = r#"[{"file":"a.ini","version":"2","name":"Ore"},{"file":"b.ini","version":"3"},{"file":"c.ini","version":"1"}]"#;
        let published: Vec<ExtensionInfo> = serde_json::from_str(published).unwrap();
        let installed = |all: &[(&str, &str)]| Status {
            extensions: all.iter().map(|(file, version)| ((*file).into(), Some((*version).into()))).collect(),
            ..Status::default()
        };
        assert_eq!(newer_extensions(&installed(&[("c.ini", "1")]), &published), None);
        let one = newer_extensions(&installed(&[("a.ini", "1"), ("c.ini", "1")]), &published).unwrap();
        assert!(one.contains("Ore") && one.contains('2'), "{one}");
        let two = newer_extensions(&installed(&[("a.ini", "1"), ("b.ini", "1")]), &published).unwrap();
        assert!(two.contains(&format!("Ore (2){}b (3)", t::common::list())), "{two}");
    }

    #[test]
    fn failed_changes_ask_for_rights_once() {
        let game = Path::new("/game/LIVE");
        let yes = Helper(RefCell::default(), || Ok(vec![Done::Finished]));
        with_rights(&yes, game, Ok(())).unwrap();
        with_rights(&yes, game, Err(anyhow::anyhow!("no such version"))).unwrap_err();
        with_rights(&yes, game, Err(failed(ErrorKind::StorageFull))).unwrap_err();
        assert!(yes.0.borrow().is_empty());

        with_rights(&yes, game, Err(failed(ErrorKind::PermissionDenied))).unwrap();
        let changes = vec![
            FileChange::Write { path: "user.cfg".into(), text: "a".into() },
            FileChange::Remove { path: "data/system.cfg".into() },
        ];
        // `FileChange` takes either separator.
        assert_eq!(*yes.0.borrow(), [Operation::ChangeGameFiles { game: game.into(), changes }]);

        // Outside the game's folder nobody is asked.
        with_rights(&yes, Path::new("/other"), Err(failed(ErrorKind::PermissionDenied))).unwrap_err();
        assert_eq!(yes.0.borrow().len(), 1);
        // Whatever the reason, such as a file another program holds.
        with_rights(&yes, game, Err(failed(ErrorKind::Other))).unwrap();
        assert_eq!(yes.0.borrow().len(), 2);
    }

    #[test]
    fn a_declined_prompt_leaves_the_first_error() {
        for answer in [|| Err(Error::Cancelled), || Err(Error::Unavailable)] {
            let no = Helper(RefCell::default(), answer);
            let error =
                with_rights(&no, Path::new("/game/LIVE"), Err(failed(ErrorKind::PermissionDenied))).unwrap_err();
            assert!(error.downcast_ref::<NotWritten>().is_some());
        }
    }
}
