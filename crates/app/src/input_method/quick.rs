//! The field over the game: its settings, and what is pasted for what was
//! typed. The field itself is `sctoolbox-quick-input`'s, only on Windows.

use super::translation::with_english;
use crate::state::Main;
use sctoolbox_core::localization::{Encoded, encode};
use sctoolbox_core::settings::{Chat, Keys, QuickInput};
use sctoolbox_quick_input::{self as quick_input, Config, Event, Failure, Hotkey};
use sctoolbox_ui::i18n::t;
use std::collections::HashMap;

#[derive(Default)]
pub struct Quick {
    pub dialog: Option<Dialog>,
    running: bool,
    /// Starting or stopping.
    pub busy: bool,
    /// The next keys pressed are the new hotkey.
    pub capturing: bool,
    /// What was pressed last can't be one.
    pub rejected: bool,
    pub problem: Option<String>,
    /// The game runs as administrator, out of our reach.
    pub elevated: bool,
    /// Lines the player was warned about; the same once more goes as it is.
    warned: Warned,
    /// Pictures show it on every system.
    pub shown: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    Question,
    Settings,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Warned {
    /// It has characters without a code.
    characters: Option<String>,
    /// It was not translated.
    translation: Option<String>,
}

impl Quick {
    pub fn is_offered(&self) -> bool {
        quick_input::AVAILABLE || self.shown
    }

    pub fn is_on(&self) -> bool {
        self.running
    }

    /// For the pictures.
    pub fn pretend_on(&mut self) {
        self.running = true;
    }
}

impl Main {
    fn quick(&self) -> QuickInput {
        self.config.as_ref().map(|config| config.input_method.quick.clone()).unwrap_or_default()
    }

    pub fn quick_hotkey(&self) -> Hotkey {
        // One that can't be (from before there were rules) is the default.
        self.quick().hotkey.map(from_keys).filter(Hotkey::is_valid).unwrap_or_default()
    }

    fn quick_config(&self) -> Config {
        config(&self.quick(), self.quick_hotkey())
    }

    /// Once, with the settings.
    pub fn start_quick_input(&mut self) {
        if self.quick().enabled {
            self.run_quick_input(true);
        }
    }

    pub fn switch_quick_input(&mut self, on: bool) {
        self.change_config(|config| config.input_method.quick.enabled = on);
        self.input_method.quick.dialog = on.then_some(Dialog::Settings);
        self.run_quick_input(on);
    }

    fn run_quick_input(&mut self, on: bool) {
        let Some(handle) = self.handle.clone() else { return };
        let config = self.quick_config();
        let quick = &mut self.input_method.quick;
        (quick.busy, quick.capturing, quick.problem, quick.elevated) = (true, false, None, false);
        let work = move || {
            if !on {
                quick_input::stop();
                return Ok(());
            }
            quick_input::start(config, move |event| handle.update(move |app, _| app.quick_event(event)))
        };
        self.run(work, move |app, started, _| {
            let quick = &mut app.input_method.quick;
            (quick.busy, quick.running) = (false, on && started.is_ok());
            if let Err(error) = started {
                tracing::error!("quick input: {error:#}");
                quick.problem = Some(t::quick_input::start_failed(format!("{error:#}")));
            }
            // The choice made meanwhile.
            app.configure_quick_input();
            app.follow_translation();
        });
    }

    fn configure_quick_input(&self) {
        if self.input_method.quick.running {
            quick_input::configure(self.quick_config());
        }
    }

    pub fn change_quick_input(&mut self, change: impl FnOnce(&mut QuickInput)) {
        self.change_config(|config| change(&mut config.input_method.quick));
        self.configure_quick_input();
    }

    /// The button with the hotkey: starts and ends waiting for another.
    pub fn capture_hotkey(&mut self) {
        let quick = &mut self.input_method.quick;
        if !quick.running {
            return;
        }
        (quick.capturing, quick.rejected) = (!quick.capturing, false);
        if quick.capturing { quick_input::capture() } else { quick_input::cancel_capture() }
    }

    pub fn close_quick_dialog(&mut self) {
        let quick = &mut self.input_method.quick;
        (quick.dialog, quick.capturing, quick.rejected) = (None, false, false);
        quick_input::cancel_capture();
    }

    fn quick_event(&mut self, event: Event) {
        let quick = &mut self.input_method.quick;
        match event {
            Event::Submit { id, text } => self.quick_submit(id, text),
            Event::Sent => quick.warned = Warned::default(),
            Event::SendFailed { id, reason } => quick_input::show_message(id, explain(reason).into(), true, false),
            Event::Moved { x, y } => self.change_config(|config| config.input_method.quick.position = Some((x, y))),
            Event::Captured(hotkey) => {
                (quick.capturing, quick.rejected) = (false, false);
                if let Some(hotkey) = hotkey {
                    self.change_quick_input(|quick| quick.hotkey = Some(to_keys(hotkey)));
                }
            }
            Event::CaptureRejected => quick.rejected = true,
            Event::GameElevated(elevated) => {
                quick.elevated = elevated;
                if elevated {
                    self.notice = Some(t::quick_input::elevated().into());
                }
            }
        }
    }

    /// Answers Enter in the field: with what goes to the game, or with why not.
    fn quick_submit(&mut self, id: u64, text: String) {
        let found = !self.install.is_empty();
        let (installation, warned) = (self.installation(), self.input_method.quick.warned.clone());
        let engine = self.translates().then(|| self.input_method.translation.engine.clone());
        let xnnpack = self.uses_xnnpack();
        let work = move || {
            // Read anew every time: it changes with the localization.
            let codes = found.then(|| installation.input_method_codes());
            let codes = codes.transpose().unwrap_or_else(|error| {
                tracing::error!("quick input: {error:#}");
                None
            });
            let translate = engine.map(|engine| {
                move |line: &str| {
                    quick_input::show_message(id, t::quick_input::translating().into(), false, true);
                    let english = engine.translate(xnnpack, line);
                    english.inspect_err(|error| tracing::error!("translation: {error:#}")).ok()
                }
            });
            answer(&text, codes.flatten().as_ref(), translate, warned)
        };
        self.run(work, move |app, (answer, warned), _| {
            app.input_method.quick.warned = warned;
            match answer {
                Ok(line) => quick_input::send(id, line),
                Err(message) => quick_input::show_message(id, message, true, false),
            }
        });
    }
}

/// The line for the game, or what to tell the player, and what they were
/// warned about by now.
fn answer(
    text: &str,
    codes: Option<&HashMap<String, String>>,
    translate: Option<impl FnOnce(&str) -> Option<String>>,
    mut warned: Warned,
) -> (Result<String, String>, Warned) {
    let Some(codes) = codes.filter(|codes| !codes.is_empty()) else {
        return (Err(t::quick_input::no_table().into()), warned);
    };
    let Encoded { text: mut line, unsupported } = encode(text, codes);
    if line.is_empty() {
        return (Err(t::quick_input::nothing().into()), warned);
    }
    if !unsupported.is_empty() && warned.characters.as_deref() != Some(text) {
        warned.characters = Some(text.to_owned());
        return (Err(t::quick_input::unsupported(unsupported.join(" "))), warned);
    }
    if let Some(translate) = translate {
        match translate(text) {
            Some(english) => line = with_english(&line, &english),
            None if warned.translation.as_deref() != Some(text) => {
                warned.translation = Some(text.to_owned());
                return (Err(t::quick_input::translate_failed().into()), warned);
            }
            None => {}
        }
    }
    warned.translation = None;
    (Ok(line), warned)
}

fn explain(reason: Failure) -> &'static str {
    match reason {
        Failure::TargetGone => t::quick_input::target_gone(),
        Failure::FocusFailed => t::quick_input::focus_failed(),
        Failure::FocusLost => t::quick_input::focus_lost(),
        Failure::ClipboardFailed => t::quick_input::clipboard_failed(),
    }
}

fn config(quick: &QuickInput, hotkey: Hotkey) -> Config {
    Config {
        hotkey,
        game_only: quick.game_only,
        open_chat: quick.chat == Chat::Open,
        send: quick.send,
        reopen_chat: quick.chat == Chat::KeepOpen,
        position: quick.position,
        hint: if quick.send { t::quick_input::hint() } else { t::quick_input::hint_no_send() }.into(),
        sending: t::quick_input::sending().into(),
    }
}

fn from_keys(Keys { vk, ctrl, alt, shift, win }: Keys) -> Hotkey {
    Hotkey { vk, ctrl, alt, shift, win }
}

fn to_keys(Hotkey { vk, ctrl, alt, shift, win }: Hotkey) -> Keys {
    Keys { vk, ctrl, alt, shift, win }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Translate = fn(&str) -> Option<String>;

    fn ask(text: &str, translate: Option<Translate>, warned: Warned) -> (Result<String, String>, Warned) {
        let codes = [("你", "IH"), ("好", "E8")].map(|(c, code)| (c.to_owned(), code.to_owned())).into();
        answer(text, Some(&codes), translate, warned)
    }

    #[test]
    fn lines_go_as_codes_with_the_english_below() {
        assert_eq!(ask("你好", None, Warned::default()).0.unwrap(), "[zh]  @IH@E8");
        let hello: Translate = |line| (line == "你好").then(|| "Hello".into());
        assert_eq!(ask("你好", Some(hello), Warned::default()).0.unwrap(), "[zh]  @IH@E8 \n[en] Hello");
    }

    #[test]
    fn a_second_enter_sends_in_spite_of_a_warning() {
        let failing: Translate = |_| None;
        let (first, warned) = ask("你😀", Some(failing), Warned::default());
        assert!(first.unwrap_err().contains("😀"));
        // Another line is warned about again.
        assert!(ask("好😀", Some(failing), warned.clone()).0.is_err());
        let (second, warned) = ask("你😀", Some(failing), warned);
        assert_eq!(second.unwrap_err(), t::quick_input::translate_failed());
        let (third, warned) = ask("你😀", Some(failing), warned);
        assert_eq!((third.unwrap().as_str(), warned.translation), ("[zh]  @IH ", None));
    }

    #[test]
    fn without_codes_nothing_goes() {
        let none = |codes| answer("你好", codes, None::<Translate>, Warned::default()).0.unwrap_err();
        assert_eq!(none(None), t::quick_input::no_table());
        assert_eq!(none(Some(&HashMap::new())), t::quick_input::no_table());
        assert_eq!(ask("  ", None, Warned::default()).0.unwrap_err(), t::quick_input::nothing());
    }

    #[test]
    fn the_settings_become_what_is_pressed() {
        let pressed = |chat, send| {
            let mut quick = QuickInput::default();
            (quick.chat, quick.send) = (chat, send);
            let config = config(&quick, Hotkey::default());
            (config.open_chat, config.send, config.reopen_chat)
        };
        assert_eq!(pressed(Chat::Open, true), (true, true, false));
        assert_eq!(pressed(Chat::KeepOpen, true), (false, true, true));
        assert_eq!(pressed(Chat::Close, false), (false, false, false));
    }
}
