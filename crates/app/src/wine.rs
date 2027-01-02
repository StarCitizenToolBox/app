//! On Linux: where the game's Wine or Proton keeps what is on `C:` elsewhere,
//! and how the launcher is started there. All of it is found; the player can
//! say it better.

use crate::settings::{pressed, setting};
use crate::state::{Main, Page};
use rune::{El, FileDialogOptions, FileDialogResult, TextEdit, Tx, row};
use rune_kit::{Kit, TextInput};
use sctoolbox_core::settings::{self as config, Settings};
use sctoolbox_core::wine::{Place, Start, prefix_at, user_at};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Action, Dialog, styled};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct Wine {
    pub place: Place,
    start: Option<Start>,
    /// The command while it is changed.
    typed: Option<TextEdit>,
}

impl Wine {
    /// Reads folders: not for the window's thread.
    pub fn find(config: &Settings) -> Self {
        let (set, launcher) = (&config.wine, config.launcher_folder.as_deref());
        let place = Place::find(set, launcher, config.game_folder.as_deref());
        let start = || {
            let launcher = sctoolbox_core::launcher::find(launcher, None, place.prefix.as_deref());
            Start::find(set, place.prefix.as_deref(), launcher.as_deref())
        };
        let start = if cfg!(windows) { None } else { start() };
        Self { place, start, typed: None }
    }
}

/// The cards for the settings.
pub fn rows(app: &Main, k: &Kit, config: &config::Wine) -> Vec<El> {
    let shown = |found: Option<&PathBuf>, about: &str| found.map_or(about.into(), |path| path.display().to_string());
    let automatic = |set: bool, forget: fn(&mut config::Wine)| {
        let forget = move |app: &mut Main, _: &mut Tx| app.change_wine(forget);
        let forget = set.then(|| Action::new("forget", t::settings::find_game(), forget).build(k));
        row().key("buttons").children(forget)
    };
    let place = &app.wine.place;

    let title = t::wine::prefix();
    let about = shown(place.prefix.as_ref(), t::wine::prefix_missing());
    let control = automatic(config.prefix.is_some(), |wine| (wine.prefix, wine.user) = (None, None));
    let prefix = pressed(setting("prefix-row", &icons::HARD_DRIVE, title, about, control), title, |_, tx| {
        choose(tx, t::wine::choose_prefix(), t::wine::no_prefix_there(), |folder| {
            let prefix = prefix_at(folder)?;
            // The user of another prefix is none of this one.
            Some(Box::new(|wine| (wine.prefix, wine.user) = (Some(prefix), None)))
        });
    });

    let title = t::wine::user();
    let about = shown(place.user.as_ref(), t::wine::user_about());
    let control = automatic(config.user.is_some(), |wine| wine.user = None);
    let user = pressed(setting("user-row", &icons::FOLDER, title, about, control), title, |_, tx| {
        choose(tx, t::wine::choose_user(), t::wine::no_user_there(), |folder| {
            let user = user_at(folder)?;
            Some(Box::new(|wine| wine.user = Some(user)))
        });
    });

    let title = t::wine::launch();
    let about = app.wine.start.as_ref().map_or_else(|| t::wine::launch_missing().into(), Start::text);
    let control = automatic(config.launch.is_some(), |wine| wine.launch = None);
    let launch = pressed(setting("launch-row", &icons::PLAY, title, about, control), title, |app, _| {
        let set = app.config.as_ref().and_then(|config| config.wine.launch.clone());
        app.wine.typed = Some(TextEdit::new(set.unwrap_or_default()));
    });
    vec![prefix, user, launch]
}

type Change = Box<dyn FnOnce(&mut config::Wine)>;

fn choose(tx: &mut Tx, title: &str, wrong: &'static str, read: fn(&Path) -> Option<Change>) {
    let options = FileDialogOptions { title: title.into(), ..FileDialogOptions::default() };
    tx.open_folder(options, move |app: &mut Main, answer: FileDialogResult, _: &mut Tx| {
        let Ok(Some(folder)) = answer else { return };
        match read(&folder) {
            Some(change) => app.change_wine(change),
            None => app.notice = Some(wrong.into()),
        }
    });
}

impl Main {
    fn change_wine(&mut self, change: impl FnOnce(&mut config::Wine)) {
        self.notice = None;
        self.change_config(|config| change(&mut config.wine));
        self.scan();
    }
}

pub fn dialog(app: &Main, page: &mut Page) {
    let Some(typed) = &app.wine.typed else { return };
    let close = |app: &mut Main| app.wine.typed = None;
    let save = Action::new("confirm", t::common::ok(), |app: &mut Main, _| {
        let Some(typed) = app.wine.typed.take() else { return };
        let command = typed.text.trim().to_owned();
        app.change_wine(|wine| wine.launch = (!command.is_empty()).then_some(command));
    });
    let cancel = Action::new("cancel", t::common::cancel(), move |app: &mut Main, _| close(app));
    let input = TextInput::new(typed)
        .label(t::wine::launch())
        .placeholder(app.wine.start.as_ref().map(Start::text).unwrap_or_default())
        .width(None)
        .on_edit(|app: &mut Main| app.wine.typed.get_or_insert_default());
    let dialog = Dialog::new("launch-command", t::wine::launch(), 560.0)
        .child(styled(t::wine::launch_about(), BODY, theme::ink()).key("about").mb(12.0))
        .child(widgets::field(page.k, input).w_full())
        .child(styled(t::wine::launch_empty(), SMALL, theme::muted()).key("empty").mt(8.0))
        .action(save.primary().build(page.k))
        .action(cancel.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}

/// For the pictures.
pub mod demo {
    use super::*;

    /// As LUG Helper sets it up.
    pub fn found(app: &mut Main) {
        let prefix = PathBuf::from("/home/citizen/Games/star-citizen");
        let user = prefix.join("drive_c/users/citizen");
        app.wine.start = Start::find(
            &config::Wine { launch: Some(prefix.join("sc-launch.sh").display().to_string()), ..Default::default() },
            None,
            None,
        );
        app.wine.place = Place { prefix: Some(prefix), user: Some(user) };
    }

    pub fn command(app: &mut Main) {
        found(app);
        app.wine.typed = Some(TextEdit::default());
    }
}
