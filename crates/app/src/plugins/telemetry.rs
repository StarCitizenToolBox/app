//! The game's telemetry for plugins: the questions whether they may read it and
//! trigger actions, turning that on in the game as well, and the switches in the
//! settings.

use super::{Ask, host, pins};
use crate::localization::with_rights;
use crate::state::{Main, Page};
use rune::{TextEdit, Tx, col, row};
use rune_kit::{Callout, TextInput};
use sctoolbox_core::localization::{Installation, Language};
use sctoolbox_elevate::Elevator;
use sctoolbox_plugins::manifest::Form;
use sctoolbox_plugins::store::Item;
use sctoolbox_telemetry::{Connection, Service, Status, allows_actions, is_passphrase, new_passphrase, passphrase_in};
use sctoolbox_telemetry::{with_actions, with_telemetry, without_actions, without_telemetry};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::BODY;
use sctoolbox_ui::widgets::{self, Action, Dialog, body, note};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

/// The open question.
#[derive(Default)]
pub struct Question {
    /// Who asks; `None` from the settings.
    pub plugin: Option<String>,
    /// Waits for the answer. Dropped, it is a no.
    pub answer: Option<Sender<bool>>,
    /// Also whether plugins may trigger actions in the game.
    pub actions: bool,
    /// Whether the plugin's paired phones may.
    pub phones: bool,
    pub(super) typed: TextEdit,
    pub(super) busy: bool,
    pub(super) problem: Option<String>,
}

enum Problem {
    /// There is no game to set up.
    NoGame,
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Problem {
    fn from(error: E) -> Self {
        Self::Other(error.into())
    }
}

fn user_config(game: &Path) -> Installation {
    // The language doesn't matter for this file.
    Installation::new(game.to_owned(), Language::Simplified)
}

/// Each channel's `user.cfg` as `change` makes it. One that can't be changed
/// keeps none of the others from it; the first error is the answer.
fn rewrite(installs: &[PathBuf], change: impl Fn(&str) -> String) -> anyhow::Result<()> {
    let rewrite = |game: &PathBuf| {
        let text = user_config(game).user_config()?;
        let next = change(&text);
        if next == text {
            return Ok(());
        }
        with_rights(&Elevator::default(), game, user_config(game).set_user_config(next))
    };
    let all: Vec<anyhow::Result<()>> = installs.iter().map(rewrite).collect();
    all.into_iter().collect()
}

/// Writes it into the `user.cfg` of every channel, with the passphrase one of
/// them has or a new one, and returns that.
fn set_up(installs: &[PathBuf]) -> Result<String, Problem> {
    let configs = installs.iter().map(|game| user_config(game).user_config());
    let configs: Vec<String> = configs.collect::<anyhow::Result<_>>()?;
    if configs.is_empty() {
        return Err(Problem::NoGame);
    }
    let known = configs.iter().find_map(|text| passphrase_in(text)).filter(|known| is_passphrase(known));
    let passphrase = known.map_or_else(new_passphrase, Ok).map_err(anyhow::Error::msg)?;
    rewrite(installs, |text| match passphrase_in(text) {
        Some(own) if own == passphrase => text.into(),
        _ => with_telemetry(text, &passphrase),
    })?;
    Ok(passphrase)
}

/// Lets tools trigger actions, in the `user.cfg` of every channel.
fn set_up_actions(installs: &[PathBuf]) -> anyhow::Result<()> {
    rewrite(installs, |text| if allows_actions(text) { text.into() } else { with_actions(text) })
}

/// The question, in the plugin's own window where it has one: `here` is that
/// window's plugin.
pub fn ask(app: &Main, page: &mut Page, here: Option<&str>) {
    let Some(Ask::Telemetry(question)) = &app.plugins.dialog else { return };
    let id = question.plugin.as_deref();
    let windowed = id.and_then(|id| app.plugins.open.get(id)).is_some_and(|open| open.form() == Form::Window);
    if here != id.filter(|_| windowed) {
        return;
    }
    let status = app.telemetry();
    // The title says it all where no plugin asks.
    let who = match id.and_then(|id| app.plugins.item(id)) {
        Some(item) if question.phones => Some(t::telemetry::phones_ask(pins::name(item), declared(item))),
        Some(item) if question.actions => Some(t::telemetry::actions_ask(pins::name(item), declared(item))),
        Some(item) => Some(t::telemetry::asks(pins::name(item))),
        None => question.actions.then(|| t::telemetry::actions_about().into()),
    };
    let point = |key: &'static str, glyph, text: &'static str| {
        let glyph = rune::icon(glyph, 18.0).color(sctoolbox_ui::theme::accent());
        row().key(key).w_full().gap(12.0).child(glyph).child(body(text).key("text").grow(1.0).min_w(0.0))
    };
    let typed = question.typed.text.trim();
    let valid = typed.is_empty() || is_passphrase(typed);
    let input = TextInput::new(&question.typed)
        .label(t::telemetry::passphrase())
        .placeholder(t::telemetry::passphrase_hint())
        .width(None)
        .invalid(!valid)
        .disabled(question.busy)
        .on_edit(|app: &mut Main| match &mut app.plugins.dialog {
            Some(Ask::Telemetry(question)) => &mut question.typed,
            _ => &mut app.plugins.search,
        });
    let close = |app: &mut Main| app.plugins.dialog = None;
    let yes = Action::new("telemetry-yes", t::telemetry::allow(), |app: &mut Main, _: &mut Tx| app.allow_telemetry())
        .primary()
        .disabled(!valid || question.busy);
    let no = Action::new("telemetry-no", t::telemetry::refuse(), move |app: &mut Main, _: &mut Tx| close(app));
    let problem = question.problem.as_ref();
    let problem = problem.map(|why| col().key("problem").w_full().child(Callout::danger().title(why).build(page.k)));
    let acts = question.actions.then(|| {
        let once = if question.phones { t::telemetry::phones_once() } else { t::telemetry::actions_once() };
        let once = point("once", &icons::TOUCH_POINTER, once);
        // What is written into the game's folder, if anything.
        let set_up = (!status.actions).then(|| point("set-up", &icons::DOCUMENT, t::telemetry::actions_set_up()));
        col().key("acts").w_full().gap(14.0).child(once).children(set_up)
    });
    let reads = !status.enabled || !question.actions;
    let reads = reads.then(|| {
        let own = col().key("reading").w_full().gap(14.0);
        own.child(point("reads", &icons::SPEED_HIGH, t::telemetry::reads()))
            .child(point("local", &icons::PLUG_CONNECTED, t::telemetry::local()))
            .child(point("all", &icons::PUZZLE, t::telemetry::all()))
    });
    let secret = (!status.enabled || !question.actions).then(|| {
        col()
            .key("passphrase")
            .w_full()
            .gap(6.0)
            .pt(4.0)
            .child(body(t::telemetry::passphrase()).key("label"))
            .child(widgets::field(page.k, input).w_full())
            .child(note(t::telemetry::passphrase_about()).key("about"))
    });
    let content = col()
        .key("telemetry")
        .w_full()
        .gap(14.0)
        .children(who.map(|who| body(who).key("who")))
        .children(acts)
        .children(reads)
        .children(secret)
        .children(problem)
        .child(note(t::telemetry::unofficial()).key("unofficial"));
    let title = match (question.actions, question.phones) {
        (_, true) => t::telemetry::phones_title(),
        (true, false) => t::telemetry::actions_title(),
        _ => t::telemetry::title(),
    };
    let dialog = Dialog::new("telemetry", title, 520.0).child(content.font(BODY));
    let dialog = dialog.action(yes.build(page.k)).action(no.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}

/// The actions a plugin's manifest lists, in words.
fn declared(item: &Item) -> String {
    let rights = item.package.iter().flat_map(|package| &package.manifest.capabilities);
    let actions =
        rights.filter(|own| own.name == "telemetry.act").filter_map(|own| own.params.get("actions")?.as_array());
    let names = actions.flatten().filter_map(|name| name.as_str());
    super::texts::actions(names)
}

/// What the settings say about it.
pub fn about(status: Status) -> &'static str {
    match status.connection {
        _ if !status.enabled => t::telemetry::off(),
        Connection::Off => t::telemetry::idle(),
        Connection::Waiting => t::telemetry::waiting(),
        Connection::Connected => t::telemetry::connected(),
        Connection::Unauthorized => t::telemetry::unauthorized(),
    }
}

impl Main {
    pub fn telemetry(&self) -> Status {
        self.plugins.telemetry.as_ref().map(Service::status).unwrap_or_default()
    }

    /// The switch in the settings.
    pub fn switch_telemetry(&mut self) {
        let Some(service) = self.plugins.telemetry.clone() else { return };
        let status = service.status();
        if !status.enabled || status.connection == Connection::Unauthorized {
            self.plugins.dialog = Some(Ask::Telemetry(Box::default()));
            return;
        }
        let installs: Vec<PathBuf> = self.installs.iter().map(PathBuf::from).collect();
        let store = self.plugins.store.clone();
        let off = move || {
            service.turn_off()?;
            store.map_or(Ok(()), |store| store.allow_no_actions())?;
            rewrite(&installs, without_telemetry)
        };
        self.run(off, say_why);
    }

    /// The one below it, for actions.
    pub fn switch_actions(&mut self) {
        let Some(service) = self.plugins.telemetry.clone() else { return };
        if !service.status().actions {
            self.plugins.dialog = Some(Ask::Telemetry(Box::new(Question { actions: true, ..Question::default() })));
            return;
        }
        let installs: Vec<PathBuf> = self.installs.iter().map(PathBuf::from).collect();
        let store = self.plugins.store.clone();
        let off = move || {
            service.allow_actions(false)?;
            store.map_or(Ok(()), |store| store.allow_no_actions())?;
            rewrite(&installs, without_actions)
        };
        self.run(off, say_why);
    }

    /// Opens the question whether the plugin's phones may trigger actions.
    /// `answer` is kept until it is answered.
    pub(super) fn ask_phone_actions(&mut self, id: &str, answer: Option<Sender<bool>>) {
        let question = Question { plugin: Some(id.into()), answer, actions: true, phones: true, ..Question::default() };
        self.plugins.dialog = Some(Ask::Telemetry(Box::new(question)));
    }

    fn allow_telemetry(&mut self) {
        let Some(service) = self.plugins.telemetry.clone() else { return };
        let Some(Ask::Telemetry(question)) = &mut self.plugins.dialog else { return };
        (question.busy, question.problem) = (true, None);
        let typed = question.typed.text.trim().to_string();
        let (actions, phones) = (question.actions, question.plugin.clone().filter(|_| question.phones));
        let installs: Vec<PathBuf> = self.installs.iter().map(PathBuf::from).collect();
        let store = self.plugins.store.clone();
        let on = move || -> Result<(), Problem> {
            if !actions || !service.status().enabled {
                let passphrase = if typed.is_empty() { set_up(&installs)? } else { typed };
                service.turn_on(&passphrase)?;
            }
            if actions && !service.status().actions {
                set_up_actions(&installs)?;
                service.allow_actions(true)?;
            }
            if let Some((store, plugin)) = store.zip(phones) {
                store.allow_actions(&plugin, true)?;
            }
            Ok(())
        };
        self.run(on, |app, done, _| {
            // Another question may be there by now, which nobody has answered.
            let Some(Ask::Telemetry(question)) = &mut app.plugins.dialog else { return };
            if !std::mem::take(&mut question.busy) {
                return;
            }
            match done {
                Ok(()) => {
                    if let Some(answer) = question.answer.take() {
                        // The plugin may be gone meanwhile.
                        let _ = answer.send(true);
                    }
                    app.plugins.dialog = None;
                }
                Err(Problem::NoGame) => question.problem = Some(t::telemetry::no_game().into()),
                Err(Problem::Other(error)) => question.problem = Some(crate::localization::explain(&error)),
            }
        });
    }
}

/// What went wrong with a switch in the settings.
fn say_why(app: &mut Main, done: anyhow::Result<()>, _: &mut Tx) {
    if let Err(error) = done {
        app.notice = Some(crate::localization::explain(&error));
    }
}

impl host::Host {
    /// Waits until the question is answered, whatever the answer.
    pub(super) fn ask_phone_actions(&self, plugin: &str) {
        let (sender, answer) = std::sync::mpsc::channel();
        let plugin = plugin.to_string();
        self.do_later(move |app, _| app.ask_phone_actions(&plugin, Some(sender)));
        let _ = answer.recv();
    }
}

impl sctoolbox_telemetry::Desk for host::Host {
    fn ask(&self, plugin: &str, actions: bool) -> bool {
        let (sender, answer) = std::sync::mpsc::channel();
        let question = Question { plugin: Some(plugin.into()), answer: Some(sender), actions, ..Question::default() };
        self.do_later(move |app, _| app.plugins.dialog = Some(Ask::Telemetry(Box::new(question))));
        answer.recv().unwrap_or(false)
    }
}

/// Keeps the settings' line about it right, for as long as the program runs.
pub fn follow(app: &mut Main, service: &Service) {
    let Some(handle) = app.handle.clone() else { return };
    app.plugins.telemetry_watch = Some(service.watch(move |_| handle.update(|_: &mut Main, _| ())));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_every_channel_up_with_one_passphrase_and_cleans_up() {
        let folder = tempfile::tempdir().unwrap();
        let games = ["LIVE", "PTU"].map(|name| folder.path().join(name));
        games.iter().for_each(|game| std::fs::create_dir(game).unwrap());
        let (live, other) = (games[0].join("user.cfg"), games[1].join("USER.cfg"));
        std::fs::write(&live, "r_width=1920\n").unwrap();
        let passphrase = set_up(&games).ok().unwrap();
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        assert!(read(&live).starts_with("r_width=1920\n"));
        assert!([&live, &other].iter().all(|path| passphrase_in(&read(path)).as_ref() == Some(&passphrase)));
        // Again: the same one.
        assert!(set_up(&games).is_ok_and(|again| again == passphrase));
        std::fs::write(&other, "server.game.telemetry.enabled=1\nserver.game.telemetry.passphrase=own\n").unwrap();
        set_up_actions(&games).unwrap();
        assert!([&live, &other].iter().all(|path| allows_actions(&read(path))));
        rewrite(&games, without_actions).unwrap();
        assert!(!allows_actions(&read(&live)) && passphrase_in(&read(&live)).is_some());
        set_up_actions(&games).unwrap();
        rewrite(&games, without_telemetry).unwrap();
        assert_eq!(read(&live), "r_width=1920\n");
        assert!(!allows_actions(&read(&other)));
        assert_eq!(passphrase_in(&read(&other)).as_deref(), Some("own"));
        // One that can't be read: the others are done all the same.
        set_up(&games).ok().unwrap();
        std::fs::remove_file(&live).unwrap();
        std::fs::create_dir(&live).unwrap();
        assert!(rewrite(&games, without_telemetry).is_err());
        assert_eq!(passphrase_in(&read(&other)).as_deref(), Some("own"));
        assert!(matches!(set_up(&[]), Err(Problem::NoGame)));
    }
}
