//! The community input method: the player writes here and pastes codes into the
//! game's chat, which shows them as Chinese to everybody who has the table.
//! [`view`] draws it. On Windows [`quick`] writes into the chat from a field
//! over the game; elsewhere [`hotkey`] opens this dialog there.

pub mod demo;
mod hotkey;
mod quick;
mod quick_view;
mod translation;
mod view;

pub use view::dialog;

use crate::localization::follow_input_method;
use crate::state::{Main, connect};
use rune::{TextEdit, Tx};
use sctoolbox_core::localization::{Encoded, encode};
use sctoolbox_ui::i18n::t;
use std::collections::HashMap;
use std::time::Duration;

/// Copying by itself waits until the player stops typing.
const PAUSE: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct InputMethod {
    step: Step,
    /// By character.
    codes: HashMap<String, String>,
    typed: TextEdit,
    /// The player may change it before it is copied.
    encoded: TextEdit,
    unsupported: Vec<String>,
    /// Counts changes of the text, to copy only the last.
    edits: u64,
    /// Counts looks at the installation, to drop answers nobody waits for.
    loads: u64,
    /// Opened with the hotkey: Enter copies and goes back to the game.
    from_game: bool,
    /// Goes back to the game as soon as the line is translated.
    leaves: bool,
    hotkey: hotkey::Hotkey,
    quick: quick::Quick,
    translation: translation::Translation,
}

#[derive(Default, PartialEq, Eq)]
enum Step {
    #[default]
    Closed,
    Looking,
    /// Asks whether to install it.
    Missing,
    Ready,
}

enum Found {
    /// The service has switched it off, or can't be asked.
    Nothing,
    NotInstalled,
    Codes(HashMap<String, String>),
}

impl Main {
    /// Once, with the settings.
    pub fn start_input_method(&mut self) {
        if self.input_method.quick.is_offered() { self.start_quick_input() } else { self.start_hotkey() }
    }

    pub fn open_input_method(&mut self) {
        let page = &mut self.input_method;
        page.from_game = false;
        page.typed.replace_text("");
        self.look_for_input_method();
    }

    fn look_for_input_method(&mut self) {
        if self.install.is_empty() {
            self.notice = Some(t::localization::no_game().into());
            return;
        }
        let page = &mut self.input_method;
        page.step = Step::Looking;
        page.leaves = false;
        page.translation.message = None;
        page.loads += 1;
        let (load, from_game, language) = (page.loads, page.from_game, self.localization.language());
        let (installation, api, dns) = (self.installation(), self.api.clone(), self.internal_dns());
        let work = move || {
            // Over the game it has to be quick: what is installed will do.
            if from_game && let Ok(Some(codes)) = installation.input_method_codes() {
                return Found::Codes(codes);
            }
            let api = connect(&api, dns);
            let published = api.input_method(language);
            if let Ok(None) = published {
                return Found::Nothing;
            }
            let info = published.as_ref().ok().and_then(Option::as_ref);
            let installed = follow_input_method(&installation, api, info).is_ok_and(|now| now.input_method.is_some());
            match installation.input_method_codes() {
                Ok(Some(codes)) if installed => Found::Codes(codes),
                // Without the service there is nothing to install.
                _ if published.is_err() => Found::Nothing,
                _ => Found::NotInstalled,
            }
        };
        self.run(work, move |app, found, tx| {
            if app.input_method.loads == load && app.input_method.step == Step::Looking {
                app.show_input_method(found, tx);
            }
        });
    }

    fn show_input_method(&mut self, found: Found, tx: &mut Tx) {
        let page = &mut self.input_method;
        page.step = match found {
            Found::Nothing => {
                self.notice = Some(t::input_method::unavailable().into());
                Step::Closed
            }
            Found::NotInstalled => Step::Missing,
            Found::Codes(codes) => {
                page.codes = codes;
                page.encode();
                tx.focus_when_shown(view::TYPED, false);
                Step::Ready
            }
        };
        if self.input_method.step == Step::Ready && self.translates() {
            self.follow_translation();
            // A line that was left here: its English is gone with the old codes.
            self.translate_typed();
        } else {
            self.input_method.translation.working = false;
        }
    }

    fn close_input_method(&mut self) {
        self.input_method.step = Step::Closed;
        self.input_method.translation.ask = None;
        if self.translates() {
            self.follow_translation();
        }
    }

    fn install_input_method(&mut self) {
        self.close_input_method();
        self.open_localization();
        self.localization.get_input_method();
    }

    fn typed(&mut self) {
        let page = &mut self.input_method;
        page.encode();
        page.leaves = false;
        let edit = page.edits;
        // It copies as well, when it is done.
        if self.translates() {
            return self.translate_typed();
        }
        if !self.config.as_ref().is_some_and(|config| config.input_method.auto_copy) {
            return;
        }
        let pause = || std::thread::sleep(PAUSE);
        self.run(pause, move |app, (), tx| {
            // Also when the dialog was closed meanwhile: what was typed is
            // wanted in the clipboard.
            let wanted = app.config.as_ref().is_some_and(|config| config.input_method.auto_copy);
            if wanted && app.input_method.edits == edit {
                app.input_method.copy(tx);
            }
        });
    }

    /// Enter after the hotkey: the text goes to the clipboard, the player to
    /// the game.
    fn back_to_game(&mut self, tx: &mut Tx) {
        let page = &mut self.input_method;
        if page.encoded.text.is_empty() {
            return;
        }
        if page.translation.working {
            page.leaves = true;
            return;
        }
        page.copy(tx);
        page.typed.replace_text("");
        page.encode();
        self.close_input_method();
        tx.minimize();
    }
}

impl InputMethod {
    fn encode(&mut self) {
        let Encoded { text, unsupported } = encode(&self.typed.text, &self.codes);
        self.edits += 1;
        self.encoded.replace_text(text);
        self.unsupported = unsupported;
    }

    fn copy(&self, tx: &mut Tx) {
        if !self.encoded.text.is_empty() {
            tx.copy(self.encoded.text.clone());
        }
    }
}
