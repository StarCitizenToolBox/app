//! What a new player sees first: whether the launcher and the game were found,
//! and where to correct it.

use crate::home::open_link;
use crate::plugins::choose;
use crate::settings::choose_game_folder;
use crate::shell::logo;
use crate::state::{Main, Page, Tab};
use rune::{El, FileDialogOptions, FileDialogResult, Tx, col, icon, row};
use rune_kit::IconButtonVariant;
use sctoolbox_core::launcher;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Action, Dialog, body, icon_button, line, press_card, row_card, styled};
use std::path::{Path, PathBuf};

/// Of the guide. A higher one shows it to everybody once more.
const VERSION: u64 = 2;
const HELP: &str = "https://support.citizenwiki.cn/t/sc-toolbox";

#[derive(Default)]
pub struct Guide {
    /// The folder the RSI Launcher is in.
    launcher: Option<PathBuf>,
    asking: Option<Missing>,
    /// The second step: which plugins.
    chooses: bool,
}

/// What the player is asked about before going on without it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    Launcher,
    Game,
}

impl Main {
    pub fn open_guide(&mut self) {
        self.guide.chooses = false;
        self.open(Tab::Guide);
        self.scan();
    }

    /// Once the settings are read and the games looked for: a new player gets
    /// the guide, and the guide the launcher, which may be beside a game.
    pub fn guide_after_scan(&mut self) {
        if self.tab != Tab::Guide && self.config.as_ref().is_some_and(|config| config.guide_version < VERSION) {
            self.open(Tab::Guide);
        }
        if self.tab == Tab::Guide {
            self.find_launcher();
        }
    }

    fn find_launcher(&mut self) {
        let chosen = self.config.as_ref().and_then(|config| config.launcher_folder.clone());
        let game = (!self.install.is_empty()).then(|| PathBuf::from(&self.install));
        let prefix = self.wine.place.prefix.clone();
        let find = move || launcher::find(chosen.as_deref(), game.as_deref(), prefix.as_deref());
        self.run(find, |app, launcher, _| app.guide.launcher = launcher);
    }

    fn next_step(&mut self, asked: Option<Missing>, tx: &mut Tx) {
        self.finish_guide(asked);
        if self.guide.chooses {
            self.begin_choice(tx);
        }
    }

    /// Asks about what is missing after `asked`, or is done.
    fn finish_guide(&mut self, asked: Option<Missing>) {
        let no_launcher = self.guide.launcher.is_none() && asked.is_none();
        let no_game = self.install.is_empty() && asked != Some(Missing::Game);
        self.guide.asking = match (no_launcher, no_game) {
            (true, _) => Some(Missing::Launcher),
            (false, true) => Some(Missing::Game),
            (false, false) => {
                // Later there is a page for them.
                if self.is_first_time() {
                    self.guide.chooses = true;
                } else {
                    self.leave_guide();
                }
                None
            }
        };
    }

    fn is_first_time(&self) -> bool {
        self.config.as_ref().is_some_and(|config| config.guide_version < VERSION)
    }

    pub fn leave_guide(&mut self) {
        self.guide.chooses = false;
        self.change_config(|config| config.guide_version = VERSION);
        self.open(Tab::Home);
    }
}

/// Whether the launcher is in this folder and not only somewhere.
fn has_launcher(folder: &Path) -> bool {
    launcher::find(Some(folder), None, None)
        .is_some_and(|found| found.starts_with(folder) || folder.starts_with(&found))
}

pub fn choose_launcher(_: &mut Main, tx: &mut Tx) {
    let options = FileDialogOptions { title: t::guide::choose_launcher().into(), ..FileDialogOptions::default() };
    tx.open_folder(options, |app: &mut Main, answer: FileDialogResult, _: &mut Tx| {
        let Ok(Some(folder)) = answer else { return };
        if !has_launcher(&folder) {
            app.notice = Some(t::guide::no_launcher_there().into());
            return;
        }
        app.notice = None;
        app.change_config(|config| config.launcher_folder = Some(folder));
        app.find_launcher();
        // It may be in another prefix, which has other games.
        app.scan();
    });
}

pub fn page(app: &Main, page: &mut Page) -> El {
    if app.guide.chooses {
        return choose::page(app, page, |app| app.guide.chooses = false);
    }
    if let Some(missing) = app.guide.asking {
        ask(missing, page);
    }
    let welcome = styled(t::guide::welcome(), theme::style(38.0, 50.0), theme::ink());
    let help = Action::new("help", t::guide::help(), |_: &mut Main, tx| open_link(tx, HELP));
    let finish = Action::new(
        "finish",
        if app.is_first_time() { t::guide::next() } else { t::guide::finish() },
        |app: &mut Main, tx| app.next_step(None, tx),
    );
    let buttons = row().key("buttons").w_full().justify_end().gap(24.0);
    let note = styled(t::guide::download_note(), SMALL, theme::muted());
    col()
        .px(32.0)
        .pb(78.0)
        .center()
        .child(logo(192.0).key("logo"))
        .child(welcome.key("welcome").mt(12.0))
        .child(body(t::guide::check_settings()).key("check").mt(24.0))
        .child(places(app, page).mt(32.0))
        .child(row().key("note").w_full().justify_end().mt(12.0).child(note))
        .child(buttons.mt(38.0).child(help.build(page.k)).child(finish.primary().build(page.k)))
}

/// The two rows, and the button that looks for both again.
fn places(app: &Main, page: &mut Page) -> El {
    let launcher = app.guide.launcher.as_ref().map(|folder| folder.display().to_string());
    let launcher_field = place(
        page,
        "guide-launcher",
        t::guide::launcher_label(),
        app,
        launcher.as_deref().unwrap_or_default(),
        launcher.as_slice(),
        |_, _| {},
    );
    let game_field =
        place(page, "guide-game", t::guide::game_label(), app, &app.install, &app.installs, |app, path| {
            app.install = path.into();
        });
    // In columns, so that the fields begin at the same place in every language.
    let column = |key: &'static str| col().key(key).gap(12.0);
    let label = |key: &'static str, text: &str| row().key(key).h(40.0).center_y().child(line(text, BODY, theme::ink()));
    let folder = |key: &'static str, label: &str, choose: fn(&mut Main, &mut Tx)| {
        icon_button(page.k, key, &icons::FOLDER_SEARCH, label, IconButtonVariant::Neutral, choose).size(40.0, 40.0)
    };
    let refresh = press_card(row_card("refresh"), t::common::refresh(), |app: &mut Main, _| app.open_guide())
        .size(40.0, 92.0)
        .radius(theme::RADIUS)
        .border(1.0, theme::white(0.08))
        .center()
        .child(if app.scanning {
            widgets::busy(page.k, 16.0)
        } else {
            icon(&icons::REFRESH, 16.0).color(theme::ink())
        });
    row()
        .key("places")
        .w_full()
        .gap(8.0)
        .child(
            column("labels")
                .child(label("launcher", t::guide::launcher_label()))
                .child(label("game", t::guide::game_label())),
        )
        .child(column("fields").grow(1.0).min_w(0.0).child(launcher_field).child(game_field))
        .child(column("folders").child(folder("launcher", t::guide::choose_launcher(), choose_launcher)).child(folder(
            "game",
            t::guide::choose_game(),
            choose_game_folder,
        )))
        .child(refresh.ml(4.0))
}

/// A field with the places that were found.
fn place(
    page: &mut Page,
    key: &str,
    label: &str,
    app: &Main,
    current: &str,
    found: &[String],
    choose: fn(&mut Main, &str),
) -> El {
    let options = found.iter().map(|path| (path.clone(), path.clone()));
    let none = found.is_empty().then(|| (String::new(), t::guide::not_found().to_owned()));
    widgets::select(
        page.k,
        &mut page.layer,
        &app.menus,
        |app: &mut Main| &mut app.menus,
        key,
        label,
        current,
        options.chain(none),
        None,
        move |app: &mut Main, path, _| choose(app, path),
    )
}

fn ask(missing: Missing, page: &mut Page) {
    let text = match missing {
        Missing::Launcher => t::guide::no_launcher(),
        Missing::Game => t::guide::no_game(),
    };
    let close = |app: &mut Main| app.guide.asking = None;
    let yes = Action::new("confirm", t::common::ok(), move |app: &mut Main, tx| app.next_step(Some(missing), tx));
    let no = Action::new("cancel", t::common::cancel(), move |app: &mut Main, _| close(app));
    let dialog = Dialog::new("guide-missing", t::guide::finish_question(), 492.0)
        .child(body(text))
        .action(yes.primary().build(page.k))
        .action(no.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}

/// For the pictures.
pub mod demo {
    use super::*;

    pub fn found(app: &mut Main) {
        app.tab = Tab::Guide;
        app.guide.launcher = Some(r"D:\Games\Roberts Space Industries\RSI Launcher".into());
    }

    pub fn plugins(app: &mut Main) {
        crate::plugins::demo::list_to_choose(app);
        choose::demo(app);
        app.guide.chooses = true;
    }

    pub fn nothing(app: &mut Main) {
        *app = Main { tab: Tab::Guide, ..Main::default() };
    }

    pub fn no_launcher(app: &mut Main) {
        nothing(app);
        app.finish_guide(None);
    }

    pub fn no_game(app: &mut Main) {
        nothing(app);
        app.finish_guide(Some(Missing::Launcher));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sctoolbox_core::settings::Settings;

    #[test]
    fn asks_about_each_thing_that_is_missing() {
        let mut app = Main { tab: Tab::Guide, config: Some(Settings::default()), ..Main::default() };
        assert!(app.handle.is_none());
        app.finish_guide(None);
        assert!(app.guide.asking == Some(Missing::Launcher));
        app.finish_guide(Some(Missing::Launcher));
        assert!(app.guide.asking == Some(Missing::Game) && app.tab == Tab::Guide);
        app.install = "/game/LIVE".into();
        app.finish_guide(Some(Missing::Launcher));
        // A new player chooses plugins next, and only once.
        assert!(app.guide.asking.is_none() && app.guide.chooses && app.tab == Tab::Guide);
        app.leave_guide();
        assert!(app.tab == Tab::Home && !app.guide.chooses);
        assert_eq!(app.config.as_ref().unwrap().guide_version, VERSION);
        app.open(Tab::Guide);
        app.finish_guide(None);
        app.finish_guide(Some(Missing::Launcher));
        assert!(app.tab == Tab::Home && !app.guide.chooses);
    }
}
