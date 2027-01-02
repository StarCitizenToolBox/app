//! `listen("hotkey", ..)`: single key combinations, named in the manifest,
//! that are heard while the game is in front.

use crate::module::{Caller, Capability, EventSource, HostError, Module, Op, Risk, Sink, Text, Value};
use crate::modules::{only_keys, strings, text};
use crate::places::{Chord, SharedApp};
use serde_json::{Value as Json, json};
use std::any::Any;

pub struct Hotkey(pub SharedApp);

impl std::str::FromStr for Chord {
    type Err = String;

    /// `Ctrl+Alt+F8`: modifiers in this order, then a letter, a digit or a
    /// function key. Keys one types with need Ctrl or Alt.
    fn from_str(text: &str) -> Result<Self, String> {
        let bad = || format!("{text:?} is no hotkey such as \"Ctrl+Alt+F8\"");
        let (mut rest, mut held) = (text, [false; 3]);
        for (held, name) in held.iter_mut().zip(["Ctrl+", "Alt+", "Shift+"]) {
            if let Some(after) = rest.strip_prefix(name) {
                (*held, rest) = (true, after);
            }
        }
        let [ctrl, alt, shift] = held;
        let function = rest.strip_prefix('F').and_then(|number| number.parse::<u8>().ok());
        let function = function.filter(|number| (1..=12).contains(number) && rest == format!("F{number}"));
        let one = rest.len() == 1 && rest.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        if function.is_none() && !(one && (ctrl || alt)) {
            return Err(bad());
        }
        Ok(Self { ctrl, alt, shift, key: rest.into() })
    }
}

impl std::fmt::Display for Chord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (held, name) in [(self.ctrl, "Ctrl+"), (self.alt, "Alt+"), (self.shift, "Shift+")] {
            f.write_str(if held { name } else { "" })?;
        }
        f.write_str(&self.key)
    }
}

impl Module for Hotkey {
    fn name(&self) -> &'static str {
        "hotkey"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "hotkey.listen",
            describe: |params| {
                only_keys(params, &["keys"])?;
                let keys = strings(params, "keys")?;
                keys.iter().try_for_each(|key| key.parse::<Chord>().map(drop))?;
                Ok(Text::new("hotkey_listen").with("keys", Value::Plain(keys.join(", "))))
            },
            risk: |_| Risk::Low,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[]
    }

    fn events(&self) -> &'static [EventSource] {
        &[EventSource { name: "hotkey", needs: Some("hotkey.listen"), live: false }]
    }

    fn subscribe(
        &self,
        _name: &str,
        params: &Json,
        caller: &Caller,
        sink: Sink,
    ) -> Result<Box<dyn Any + Send>, HostError> {
        let key = text(params, "key")?;
        let granted = caller.grants.iter().any(|grant| strings(grant, "keys").is_ok_and(|keys| keys.contains(&key)));
        if !granted {
            return Err(HostError::denied(format!("the manifest doesn't name the hotkey {key:?}")));
        }
        let chord = key.parse().map_err(HostError::invalid)?;
        self.0.hotkey(&caller.plugin, &chord, Box::new(move || sink.send(json!({}))))
    }

    fn call(&self, op: &str, _args: &Json, _caller: &Caller) -> Result<Json, HostError> {
        Err(HostError::invalid(format!("there is no hotkey.{op}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys_have_one_form() {
        for good in ["Ctrl+Alt+F8", "F9", "Shift+F1", "Ctrl+Shift+K", "Alt+7"] {
            assert_eq!(good.parse::<Chord>().map(|chord| chord.to_string()), Ok(good.to_string()));
        }
        for bad in ["", "K", "Shift+K", "Alt+Ctrl+F8", "ctrl+F8", "F13", "F08", "Ctrl+", "Ctrl+KK", "Ctrl+Space"] {
            assert!(bad.parse::<Chord>().is_err(), "{bad}");
        }
    }
}
