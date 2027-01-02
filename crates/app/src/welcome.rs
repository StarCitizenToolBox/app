//! What everybody has to agree to before the first use: that this program is
//! free, so that nobody pays for it, and the terms. Until then nothing starts.

use crate::home::open_link;
use crate::state::{Main, Page};
use rune::{El, TextEdit, Tx, row};
use rune_kit::TextInput;
use sctoolbox_core::settings::Settings;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::widgets::{self, Action, Dialog, body};

/// Of the terms. A higher one asks everybody once more; v3 had the first.
const TERMS: u64 = 1;
const SOURCE: &str = "https://github.com/StarCitizenToolBox/app";
const STORE: &str = "https://apps.microsoft.com/detail/9NF3SWFWNKL1";
const TEAM: &str = "https://www.starcitizenzw.com/";
const PRIVACY: &str = "https://github.com/StarCitizenToolBox/app/blob/main/Privacy.md";

#[derive(Default)]
pub struct Welcome {
    /// Nobody is there to agree in pictures and scripts.
    pub asks: bool,
    started: bool,
    typed: TextEdit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Free,
    Terms,
}

fn step(settings: &Settings) -> Option<Step> {
    if !settings.knows_it_is_free {
        return Some(Step::Free);
    }
    (settings.terms_version < TERMS).then_some(Step::Terms)
}

impl Main {
    fn welcome_step(&self) -> Option<Step> {
        self.config.as_ref().filter(|_| self.welcome.asks).and_then(step)
    }

    /// After every look for games, and when everything is agreed to: what needs
    /// the network, and what goes on from the last run.
    pub fn proceed(&mut self) {
        if self.welcome_step().is_some() {
            return;
        }
        if self.config.is_some() && !std::mem::replace(&mut self.welcome.started, true) {
            if let Some(handle) = self.handle.as_ref().and_then(|handle| handle.app()).cloned() {
                crate::notify::start(handle);
            }
            self.look_regularly();
            self.greet_server();
            self.resume_downloads();
            self.start_input_method();
        }
        self.guide_after_scan();
        self.check_localizations();
        self.load_home();
    }

    fn typed_it(&self) -> bool {
        self.welcome.typed.text.trim() == t::welcome::free_typed()
    }

    fn know_it_is_free(&mut self) {
        if self.typed_it() {
            self.change_config(|config| config.knows_it_is_free = true);
            self.proceed();
        }
    }
}

pub fn dialog(app: &Main, page: &mut Page) {
    let dialog = match app.welcome_step() {
        Some(Step::Free) => free(app, page),
        Some(Step::Terms) => terms(page),
        None => return,
    };
    // Escape is no answer.
    page.layer.push(dialog.build(page.window, |_: &mut Main| {}));
}

fn quit(page: &Page, label: &'static str) -> El {
    Action::new("quit", label, |_: &mut Main, tx: &mut Tx| tx.quit()).build(page.k)
}

fn free(app: &Main, page: &Page) -> Dialog {
    let words = t::welcome::free_typed();
    let input = TextInput::new(&app.welcome.typed)
        .label(t::welcome::free_hint(words))
        .placeholder(t::welcome::free_hint(words))
        .width(None)
        .on_edit(|app: &mut Main| &mut app.welcome.typed)
        .on_submit(|app: &mut Main, _| app.know_it_is_free())
        .autofocus();
    let agree = Action::new("agree", t::welcome::go_on(), |app: &mut Main, _| app.know_it_is_free());
    Dialog::new("welcome-free", t::welcome::free(), 560.0)
        .child(body(t::welcome::free_about(words)).mb(16.0))
        .child(widgets::field(page.k, input).w_full())
        .action(agree.primary().disabled(!app.typed_it()).build(page.k))
        .action(quit(page, t::welcome::quit()))
}

fn terms(page: &Page) -> Dialog {
    let link = |key: &'static str, label: &'static str, address: &'static str| {
        Action::new(key, label, move |_: &mut Main, tx| open_link(tx, address)).small().build(page.k)
    };
    let links = row()
        .w_full()
        .gap(8.0)
        .pt(16.0)
        .wrap()
        .child(link("source", t::about::source_code(), SOURCE))
        .child(link("store", t::welcome::store(), STORE))
        .child(link("team", t::welcome::team(), TEAM))
        .child(link("privacy", t::welcome::privacy(), PRIVACY));
    let agree = Action::new("agree", t::welcome::agree(), |app: &mut Main, _| {
        app.change_config(|config| config.terms_version = TERMS);
        app.proceed();
    });
    Dialog::new("welcome-terms", t::welcome::terms(), 640.0)
        .child(body(t::welcome::terms_about()))
        .child(links)
        .action(agree.primary().build(page.k))
        .action(quit(page, t::welcome::refuse()))
}

/// For demo scenes.
pub fn demo(app: &mut Main, knows: bool) {
    app.welcome.asks = true;
    app.config.get_or_insert_default().knows_it_is_free = knows;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_are_asked_once() {
        let mut app = Main { config: Some(Settings::default()), ..Main::default() };
        assert_eq!(app.welcome_step(), None, "nobody is there");
        app.welcome.asks = true;
        assert_eq!(app.welcome_step(), Some(Step::Free));
        app.welcome.typed = TextEdit::new("yes");
        app.know_it_is_free();
        assert_eq!(app.welcome_step(), Some(Step::Free));
        app.welcome.typed = TextEdit::new(format!(" {} ", t::welcome::free_typed()));
        app.know_it_is_free();
        assert_eq!(app.welcome_step(), Some(Step::Terms));
        app.change_config(|config| config.terms_version = TERMS);
        assert_eq!(app.welcome_step(), None);
    }
}
