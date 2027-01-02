//! The RSI Launcher in the player's language, and with more downloads at a
//! time: the dialog over the home page and the localization dialog.

use crate::localization::{cache, elevate, title, waiting};
use crate::state::{Main, Page, connect};
use anyhow::Result;
use rune::{Color, El, FileDialogOptions, Icon, TextStyle, Tx, col, el, icon, row};
use rune_kit::{Kit, Switch};
use sctoolbox_core::files;
use sctoolbox_core::launcher::{self as core, Language, Options};
use sctoolbox_core::usage::Outcome;
use sctoolbox_elevate::{Elevator, Operation, Run};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, BODY};
use sctoolbox_ui::widgets::{self, Action, Dialog, line, press_card, row_card, styled};
use sctoolbox_ui::{icons, motion};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SMALL_TEXT: TextStyle = theme::style(13.0, 19.0);
const RED: u32 = 0x9B_0707;
/// Fluent's.
const ORANGE: u32 = 0xF7_630C;

#[derive(Default)]
pub struct Launcher {
    open: bool,
    /// What it is busy with.
    step: Option<Step>,
    /// `None` while there is none.
    found: Option<core::Launcher>,
    script: Script,
    options: Options,
    extras: bool,
    /// Shows what to know before the extras.
    notice: bool,
    problem: Option<String>,
    /// Counts reads, to drop answers nobody waits for any more.
    loads: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Reading,
    Loading,
    Generating,
    Installing,
    Restoring,
}

impl Step {
    /// These end before the dialog does.
    fn writes(self) -> bool {
        matches!(self, Self::Generating | Self::Installing | Self::Restoring)
    }
}

/// The published one for the launcher's version.
#[derive(Default)]
enum Script {
    #[default]
    Unknown,
    /// There is none.
    Unsupported,
    Failed(String),
    Ready(Arc<str>),
}

/// Exchanges the page's script, or puts the launcher's own back without one;
/// once more as administrator if that failed, which asks the player.
fn write(elevator: &impl Run, launcher: core::Launcher, script: Option<String>) -> Result<()> {
    let result = match &script {
        Some(script) => launcher.patch(script),
        None => launcher.restore(),
    };
    let Err(error) = result else { return Ok(()) };
    // Without an archive there is nothing to change.
    let kind = files::system_error(&error).filter(|kind| *kind != ErrorKind::NotFound);
    if !kind.is_some_and(sctoolbox_elevate::rights_may_help) {
        return Err(error);
    }
    let program = launcher.folder.join(core::PROGRAM);
    let operation = match script {
        Some(script) => Operation::PatchRsiLauncher { launcher: program, version: launcher.version, script },
        None => Operation::RestoreRsiLauncher { launcher: program },
    };
    elevate(elevator, operation, error)
}

impl Main {
    pub fn open_launcher(&mut self) {
        self.usage.count("rsi_launcher_mod_launch", Outcome::Begun, None);
        self.launcher = Launcher { open: true, loads: self.launcher.loads, ..Launcher::default() };
        self.read_launcher();
    }

    fn close_launcher(&mut self) {
        if !self.launcher.step.is_some_and(Step::writes) {
            self.launcher.open = false;
            self.launcher.loads += 1;
        }
    }

    /// Looks for the launcher and at what is in it, then asks for its script.
    fn read_launcher(&mut self) {
        let config = self.config.as_ref();
        let chosen = config.and_then(|config| config.launcher_folder.clone());
        let game = (!self.install.is_empty()).then(|| PathBuf::from(&self.install));
        let game = game.or_else(|| config?.game_folder.clone());
        let prefix = self.wine.place.prefix.clone();
        let page = &mut self.launcher;
        page.loads += 1;
        page.step = self.handle.is_some().then_some(Step::Reading);
        page.found = None;
        page.script = Script::Unknown;
        let load = page.loads;
        let work = move || {
            let found = core::find(chosen.as_deref(), game.as_deref(), prefix.as_deref());
            (found.map(|folder| core::Launcher::read(&folder)), core::is_running())
        };
        self.run(work, move |app, (found, running), _| {
            let page = &mut app.launcher;
            if page.loads != load {
                return;
            }
            page.step = None;
            if running && page.problem.is_none() {
                page.problem = Some(t::launcher::running().into());
            }
            match found {
                Some(Ok(launcher)) => {
                    page.options = launcher.options;
                    page.found = Some(launcher);
                    app.load_launcher_script();
                }
                Some(Err(error)) => {
                    tracing::error!("launcher: {error:#}");
                    page.problem = Some(t::launcher::read_failed(format!("{error:#}")));
                }
                None => {}
            }
        });
    }

    fn load_launcher_script(&mut self) {
        let Some(version) = self.launcher.found.as_ref().map(|launcher| launcher.version.clone()) else { return };
        self.launcher.step = Some(Step::Loading);
        let (load, api, dns) = (self.launcher.loads, self.api.clone(), self.internal_dns());
        let work = move || connect(&api, dns).launcher_script(&version, &cache()?.join("launcher"));
        self.run(work, move |app, script, _| {
            let page = &mut app.launcher;
            if page.loads != load {
                return;
            }
            page.step = None;
            page.script = match script {
                Ok(Some(script)) => {
                    // What is installed stays chosen.
                    page.options = page.options.or(Options::read(&script));
                    Script::Ready(script.into())
                }
                Ok(None) => Script::Unsupported,
                Err(error) => {
                    tracing::warn!("launcher script: {error:#}");
                    Script::Failed(format!("{error:#}"))
                }
            };
        });
    }

    fn install_launcher_script(&mut self) {
        if let Script::Ready(script) = &self.launcher.script {
            let (script, options) = (script.clone(), self.launcher.options);
            self.change_launcher(Step::Generating, move || Some(options.write(&script)));
        }
    }

    /// With what `make` returns, unless the launcher runs: it may be reading
    /// its files.
    fn change_launcher(&mut self, step: Step, make: impl FnOnce() -> Option<String> + Send + 'static) {
        let page = &mut self.launcher;
        let Some(launcher) = page.found.clone().filter(|_| page.step.is_none() && self.handle.is_some()) else {
            return;
        };
        page.step = Some(step);
        page.problem = None;
        let work = || (!core::is_running()).then(make);
        self.run(work, move |app, script, _| {
            let Some(script) = script else {
                app.launcher.step = None;
                app.launcher.problem = Some(t::launcher::running().into());
                return;
            };
            if script.is_some() {
                app.launcher.step = Some(Step::Installing);
            }
            let (folder, usage) = (launcher.folder.clone(), app.usage.clone());
            let work = move || match script {
                Some(_) => {
                    usage.around("rsi_launcher_mod_apply", None, || write(&Elevator::default(), launcher, script))
                }
                None => write(&Elevator::default(), launcher, script),
            };
            app.run(work, move |app, result, _| {
                if let Err(error) = result {
                    tracing::error!("launcher: {error:#}");
                    app.launcher.problem = Some(explain(&error, &folder));
                }
                app.read_launcher();
            });
        });
    }
}

/// What to tell the player.
fn explain(error: &anyhow::Error, folder: &Path) -> String {
    let denied = files::system_error(error) == Some(ErrorKind::PermissionDenied);
    if denied { t::launcher::no_permission(folder.display()) } else { format!("{error:#}") }
}

fn choose_folder(_: &mut Main, tx: &mut Tx) {
    let options = FileDialogOptions { title: t::guide::choose_launcher().into(), ..FileDialogOptions::default() };
    tx.open_folder(options, |app: &mut Main, answer, _| {
        let Ok(Some(folder)) = answer else { return };
        let Some(folder) = core::find_at(&folder) else {
            app.launcher.problem = Some(t::guide::no_launcher_there().into());
            return;
        };
        app.launcher.problem = None;
        app.change_config(|config| config.launcher_folder = Some(folder));
        app.read_launcher();
    });
}

/// Puts the dialog on `page.layer` while it is open.
pub fn dialog(app: &Main, page: &mut Page) {
    let shown = &app.launcher;
    if !shown.open {
        return;
    }
    let head = title(t::launcher::title(), |app, _| app.close_launcher());
    let head = head.opacity(if shown.step.is_some_and(Step::writes) { 0.5 } else { 1.0 });
    // The launcher needs no game: what this dialog does works without one.
    let no_game = app.install.is_empty() && !app.scanning;
    let no_game = no_game.then(|| bar("no-game", ORANGE, &icons::INFO, t::launcher::no_game()));
    let problem = shown.problem.as_ref().map(|problem| bar("problem", RED, &icons::WARNING, problem));
    let content = match shown.step {
        Some(step) => vec![waiting(page.k, working(step))],
        None => content(app, page),
    };
    let parts = no_game.into_iter().chain(problem).chain(content);
    let dialog = parts.fold(Dialog::with_title("launcher", head, page.window.0 * 0.48), Dialog::child);
    page.layer.push(dialog.build(page.window, Main::close_launcher));
    if shown.notice {
        notice(page);
    }
}

fn working(step: Step) -> &'static str {
    match step {
        Step::Reading => t::launcher::reading(),
        Step::Loading => t::launcher::loading(),
        Step::Generating => t::launcher::generating(),
        Step::Installing => t::launcher::installing(),
        Step::Restoring => t::launcher::restoring(),
    }
}

fn bar(key: &'static str, fill: u32, glyph: &'static Icon, text: &str) -> El {
    row()
        .key(key)
        .w_full()
        .mb(12.0)
        .px(14.0)
        .py(12.0)
        .gap(12.0)
        .radius(theme::RADIUS)
        .fill(Color::srgb(fill))
        .child(icon(glyph, 16.0).color(theme::ink()).my(2.0))
        .child(styled(text, BODY, theme::ink()).key("text").grow(1.0))
}

fn content(app: &Main, page: &mut Page) -> Vec<El> {
    let shown = &app.launcher;
    let Some(launcher) = &shown.found else { return missing(shown, page.k) };
    let status = if launcher.patched { t::launcher::installed() } else { t::launcher::not_installed() };
    let facts = row()
        .key("facts")
        .w_full()
        .gap(12.0)
        .child(line(t::launcher::version(&launcher.version), BODY, theme::muted()).key("version").grow(1.0))
        .child(line(t::launcher::patch_status(status), BODY, theme::muted()).key("status"));
    let gap = if matches!(shown.script, Script::Ready(_)) { 24.0 } else { 12.0 };
    let mut parts = vec![facts.mb(gap)];
    let mut buttons = Vec::new();
    match &shown.script {
        Script::Ready(_) => {
            parts.extend(shown.options.language.map(|current| language(app, page, current)));
            if let Some(boost) = shown.options.boost {
                let card = motion::unfold("extra-parts", boost_card(boost, page.k), shown.extras);
                parts.push(col().key("more").w_full().child(extras_button(shown.extras)).child(card));
            }
            let install = |app: &mut Main, _: &mut Tx| app.install_launcher_script();
            buttons.push(Action::new("install", t::launcher::install(), install).primary().build(page.k));
        }
        Script::Unsupported => parts.push(styled(t::launcher::unsupported(), BODY, theme::ink()).key("unsupported")),
        Script::Failed(error) => {
            parts.push(styled(t::launcher::load_failed(error), BODY, theme::ink()).key("failed"));
            buttons.push(retry(page.k));
        }
        Script::Unknown => {}
    }
    if launcher.restorable {
        let restore = |app: &mut Main, _: &mut Tx| app.change_launcher(Step::Restoring, || None);
        buttons.push(Action::new("restore", t::launcher::restore(), restore).build(page.k));
    }
    let folder = launcher.folder.clone();
    let open = move |app: &mut Main, tx: &mut Tx| app.show_folder(&folder, tx);
    buttons.push(Action::new("open-folder", t::downloads::open_folder(), open).build(page.k));
    let buttons = row().key("buttons").w_full().justify_center().flex_wrap().gap(12.0).children(buttons);
    parts.push(buttons.mt(12.0));
    // v3 left nothing to restore.
    let reinstall = launcher.patched && !launcher.restorable;
    let hint = if reinstall { t::launcher::uninstall_hint() } else { t::launcher::uninstall_here() };
    parts.push(styled(hint, SMALL_TEXT, theme::muted()).key("hint").mt(16.0));
    parts
}

/// No launcher, or one that can't be read, which the problem tells.
fn missing(shown: &Launcher, k: &Kit) -> Vec<El> {
    let text = shown.problem.is_none().then(|| styled(t::launcher::not_found(), BODY, theme::ink()).key("missing"));
    let choose = Action::new("choose", t::launcher::choose_folder(), choose_folder).build(k);
    let buttons = row().key("buttons").w_full().mt(16.0).justify_center().gap(12.0);
    text.into_iter().chain([buttons.child(choose).child(retry(k))]).collect()
}

fn retry(k: &Kit) -> El {
    let again = |app: &mut Main, _: &mut Tx| {
        app.launcher.problem = None;
        app.read_launcher();
    };
    Action::new("retry", t::common::retry(), again).build(k)
}

/// What a choice is about, and its control.
fn choice(key: &'static str, title: &'static str, about: &'static str, control: El) -> El {
    let text = col()
        .key("text")
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(styled(title, BODY, theme::ink()).key("title"))
        .child(styled(about, SMALL_TEXT, theme::muted()).key("about"));
    row_card(key).w_full().padding(12.0).mb(12.0).gap(12.0).radius(12.0).child(text).child(control)
}

fn language(app: &Main, page: &mut Page, current: Language) -> El {
    let select = widgets::select(
        page.k,
        &mut page.layer,
        &app.menus,
        |app: &mut Main| &mut app.menus,
        "launcher-language",
        t::launcher::language_title(),
        current.id(),
        Language::ALL.map(|language| (language.id().to_owned(), language.name().to_owned())),
        Some(130.0),
        |app: &mut Main, id, _| app.launcher.options.language = Language::from_id(id),
    );
    choice("language", t::launcher::language_title(), t::launcher::language_about(), select)
}

fn extras_button(open: bool) -> El {
    let (glyph, text) = match open {
        true => (&icons::CHEVRON_UP, t::launcher::hide_extras()),
        false => (&icons::CHEVRON_DOWN, t::launcher::show_extras()),
    };
    press_card(row().key("extras"), text, |app: &mut Main, _| {
        let page = &mut app.launcher;
        // Opening them needs to know the risk first.
        (page.notice, page.extras) = (!page.extras, false);
    })
    .w_full()
    .h(34.0)
    .mb(12.0)
    .gap(12.0)
    .center()
    .radius(theme::RADIUS)
    .child(icon(glyph, 16.0).color(theme::ink()))
    .child(line(text, BODY, theme::ink()).key("text"))
}

fn boost_card(on: bool, k: &Kit) -> El {
    let label = t::launcher::boost_title();
    let switch = Switch::new(on).label(label).hide_label().on_toggle(move |app: &mut Main| {
        app.launcher.options.boost = Some(!on);
    });
    choice("boost", label, t::launcher::boost_about(), el().key("switch").child(switch.build(k)))
}

fn notice(page: &mut Page) {
    let close = |app: &mut Main| app.launcher.notice = false;
    let confirm = Action::new("confirm", t::common::ok(), |app: &mut Main, _: &mut Tx| {
        (app.launcher.notice, app.launcher.extras) = (false, true);
    });
    let cancel = Action::new("cancel", t::common::cancel(), move |app: &mut Main, _: &mut Tx| close(app));
    let dialog = Dialog::new("launcher-notice", t::launcher::notice_title(), page.window.0 * 0.55)
        .child(widgets::body(t::launcher::notice()).key("text"))
        .action(confirm.primary().build(page.k))
        .action(cancel.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}

/// For the pictures.
pub mod demo {
    use super::*;

    pub fn open(app: &mut Main) {
        let options = Options { language: Some(Language::Simplified), boost: Some(false) };
        let folder = r"C:\Program Files\Roberts Space Industries\RSI Launcher".into();
        app.launcher = Launcher {
            open: true,
            found: Some(core::Launcher { folder, version: "b2243dcc".into(), ..core::Launcher::default() }),
            script: Script::Ready("".into()),
            options,
            ..Launcher::default()
        };
    }

    pub fn patched(app: &mut Main) {
        open(app);
        if let Some(launcher) = &mut app.launcher.found {
            (launcher.patched, launcher.restorable) = (true, true);
        }
    }

    pub fn extras(app: &mut Main) {
        open(app);
        app.launcher.extras = true;
    }

    pub fn notice(app: &mut Main) {
        open(app);
        app.launcher.notice = true;
    }

    pub fn loading(app: &mut Main) {
        open(app);
        app.launcher.step = Some(Step::Loading);
    }

    pub fn unsupported(app: &mut Main) {
        open(app);
        app.launcher.script = Script::Unsupported;
        if let Some(launcher) = &mut app.launcher.found {
            launcher.patched = true; // By v3.
        }
    }

    pub fn failed(app: &mut Main) {
        open(app);
        app.launcher.script = Script::Failed("timeout: connect".into());
        app.launcher.problem = Some(t::launcher::running().into());
    }

    pub fn no_game(app: &mut Main) {
        open(app);
        app.installs.clear();
        app.install.clear();
    }

    pub fn not_found(app: &mut Main) {
        open(app);
        app.launcher.found = None;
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

    fn launcher(folder: &Path) -> core::Launcher {
        core::Launcher { folder: folder.into(), version: "b2243dcc".into(), ..core::Launcher::default() }
    }

    #[test]
    fn without_a_launcher_nobody_is_asked() {
        let yes = Helper(RefCell::default(), || Ok(vec![Done::Finished]));
        let gone = launcher(Path::new("/gone/RSI Launcher"));
        write(&yes, gone.clone(), None).unwrap_err();
        write(&yes, gone, Some("SC_TOOLBOX".into())).unwrap_err();
        assert!(yes.0.borrow().is_empty());
    }

    /// Needs a user that permissions apply to.
    #[cfg(unix)]
    #[test]
    fn a_failed_change_asks_for_the_same() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("sctoolbox-launcher-{}", std::process::id()));
        let archive = folder.join("resources/app.asar");
        files::write_atomic(&archive, b"").unwrap();
        std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o000)).unwrap();
        let yes = Helper(RefCell::default(), || Ok(vec![Done::Finished]));
        let no = Helper(RefCell::default(), || Err(Error::Cancelled));
        let patched = write(&yes, launcher(&folder), Some("SC_TOOLBOX".into()));
        let restored = write(&yes, launcher(&folder), None);
        let declined = write(&no, launcher(&folder), None);
        std::fs::remove_dir_all(&folder).unwrap();
        patched.and(restored).unwrap();
        let program = folder.join("RSI Launcher.exe");
        let patch = Operation::PatchRsiLauncher {
            launcher: program.clone(),
            version: "b2243dcc".into(),
            script: "SC_TOOLBOX".into(),
        };
        assert_eq!(*yes.0.borrow(), [patch, Operation::RestoreRsiLauncher { launcher: program }]);
        assert_eq!(files::system_error(&declined.unwrap_err()), Some(ErrorKind::PermissionDenied));
    }

    #[test]
    fn the_dialog_stays_until_all_is_written() {
        let mut app = Main::default();
        demo::open(&mut app);
        app.launcher.step = Some(Step::Installing);
        app.close_launcher();
        assert!(app.launcher.open);
        app.launcher.step = Some(Step::Loading);
        app.close_launcher();
        assert!(!app.launcher.open);
    }
}
