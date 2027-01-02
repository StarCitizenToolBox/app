//! A key that opens the dialog from every program, where there is no
//! [`quick`](super::quick) input. The system watches it for us (the desktop's
//! portal on Wayland), and nothing is typed into the game.

use super::Step;
use super::view::TYPED;
use crate::state::{Handle, Main};
use rune::{Shortcut, ShortcutError, ShortcutId, Tx};
use rune_kit::headless::ShortcutRecorderState;
use sctoolbox_ui::i18n::t;

/// As in the Flutter app.
const DEFAULT: &str = "ctrl+alt+enter";
/// The portal keeps the player's choice by it.
const ID: &str = "input-method";

#[derive(Default)]
pub struct Hotkey {
    pub recorder: ShortcutRecorderState,
    registered: Option<ShortcutId>,
    /// The system is asked, which may ask the player.
    pub asking: bool,
    pub problem: Option<String>,
}

impl Main {
    /// Once, with the settings.
    pub fn start_hotkey(&mut self) {
        let Some(config) = self.config.as_ref().map(|config| &config.input_method) else { return };
        let enabled = config.hotkey_enabled;
        let shortcut = config.hotkey.as_deref().unwrap_or(DEFAULT).parse().or_else(|_| DEFAULT.parse()).ok();
        self.input_method.hotkey.recorder = ShortcutRecorderState::new(shortcut);
        if enabled {
            self.register_hotkey(true);
        }
    }

    pub fn switch_hotkey(&mut self) {
        let on = self.config.as_ref().is_some_and(|config| config.input_method.hotkey_enabled);
        self.change_config(|config| config.input_method.hotkey_enabled = !on);
        self.register_hotkey(!on);
    }

    /// The player pressed another one. `Err` leaves the old.
    pub fn choose_hotkey(&mut self, shortcut: Option<&Shortcut>) -> Result<(), ShortcutError> {
        // Backspace would leave none; the switch is for that.
        let Some(shortcut) = shortcut else { return Err(ShortcutError::InvalidAccelerator(String::new())) };
        self.input_method.hotkey.recorder = ShortcutRecorderState::new(Some(shortcut.clone()));
        let text = shortcut.to_string();
        self.change_config(|config| config.input_method.hotkey = Some(text));
        if self.config.as_ref().is_some_and(|config| config.input_method.hotkey_enabled) {
            self.register_hotkey(true);
        }
        Ok(())
    }

    /// Gives the old one back, then asks for the chosen one if it is to be
    /// `on`. Not on the window's thread: on Wayland the player may be asked.
    fn register_hotkey(&mut self, on: bool) {
        let handle = self.handle.as_ref().and_then(Handle::app).cloned();
        let hotkey = &mut self.input_method.hotkey;
        let (Some(handle), Some(shortcut)) = (handle, hotkey.recorder.shortcut().cloned()) else { return };
        let old = hotkey.registered.take();
        hotkey.asking = on;
        hotkey.problem = None;
        let description = t::input_method::title();
        let work = move || {
            if let Some(Err(error)) = old.map(|old| handle.unregister_shortcut(old)) {
                tracing::warn!("old hotkey: {error}");
            }
            on.then(|| handle.register_shortcut_named(shortcut, ID, description, Main::hotkey_pressed)).transpose()
        };
        self.run(work, |app, registered, _| {
            app.input_method.hotkey.asking = false;
            match registered {
                Ok(id) => app.input_method.hotkey.registered = id,
                Err(error) => {
                    tracing::warn!("hotkey: {error}");
                    app.input_method.hotkey.problem = Some(explain(&error));
                    // Another program may be gone at the next start. A no stays
                    // one: asking every time would be a nuisance.
                    if matches!(error, ShortcutError::PermissionDenied | ShortcutError::Unsupported) {
                        app.change_config(|config| config.input_method.hotkey_enabled = false);
                    }
                }
            }
        });
    }

    fn hotkey_pressed(&mut self, tx: &mut Tx) {
        let Some(handle) = self.handle.as_ref().and_then(Handle::app) else { return };
        // Wayland gives the focus only for what the player did.
        match tx.activation_token() {
            Some(token) => handle.activate(token),
            None => handle.open(),
        }
        let page = &mut self.input_method;
        page.from_game = true;
        if page.step == Step::Ready {
            tx.focus(TYPED, false);
        } else {
            self.look_for_input_method();
        }
    }
}

fn explain(error: &ShortcutError) -> String {
    match error {
        ShortcutError::Conflict => t::input_method::hotkey_taken().into(),
        ShortcutError::Unsupported => t::input_method::hotkey_unsupported().into(),
        ShortcutError::PermissionDenied => t::input_method::hotkey_denied().into(),
        other => t::input_method::hotkey_failed(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_a_hotkey() {
        let shortcut: Shortcut = DEFAULT.parse().unwrap();
        shortcut.require_modifier().unwrap();
        // Read back as it is saved.
        assert_eq!(shortcut.to_string(), DEFAULT);
    }
}
