//! Recording one input: the next thing pressed, turned or moved on the devices
//! asked for. Only the finished binding gets out, never the events on the way:
//! whoever asks can't use it to read along.

use crate::capture::{Event, Hardware, Motion};
use crate::editor::device_name;
use sctoolbox_core::keybinding::{ConnectedDevice, Device};
use sctoolbox_plugins::module::InputEvent;
use serde::{Deserialize, Serialize};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Outcome {
    Captured(Captured),
    /// Nothing came in time.
    Timeout,
    /// Cancelled, or the page lost the keyboard.
    Cancelled,
}

/// A finished input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Captured {
    #[serde(with = "device_name")]
    pub device: Device,
    /// The game's token without the device: `lalt+button3`.
    pub body: String,
    /// The stick or pad it came from.
    pub source: Option<Source>,
}

/// A connected device, so that the keybindings module can find its number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub id: String,
    pub name: String,
    pub vendor: u16,
    pub product: u16,
}

#[derive(Debug)]
pub enum RecordError {
    /// Another recording runs.
    Busy,
    /// Sticks and pads can't be read.
    Unavailable(anyhow::Error),
}

pub struct Recorder {
    hardware: Arc<dyn Hardware>,
    running: Mutex<Option<Recording>>,
}

struct Recording {
    session: u64,
    wanted: Vec<Device>,
    /// Keyboard modifiers.
    held: Vec<&'static str>,
    /// A modifier with nothing pressed since: letting go of it binds the
    /// modifier itself.
    alone: Option<&'static str>,
    done: Sender<Outcome>,
}

impl Recorder {
    pub fn new(hardware: Arc<dyn Hardware>) -> Arc<Self> {
        Arc::new(Self { hardware, running: Mutex::default() })
    }

    /// Waits for the next input on one of the `wanted` devices.
    pub fn record(
        self: &Arc<Self>,
        session: u64,
        wanted: Vec<Device>,
        timeout: Duration,
    ) -> Result<Outcome, RecordError> {
        let sticks = wanted.iter().any(|d| matches!(d, Device::Joystick | Device::Gamepad));
        let (done, finished) = channel();
        {
            let mut running = self.running();
            if running.is_some() {
                return Err(RecordError::Busy);
            }
            *running = Some(Recording { session, wanted, held: Vec::new(), alone: None, done });
        }
        let weak = Arc::downgrade(self);
        let listen = || {
            self.hardware.listen(Box::new(move |event| {
                if let Some(recorder) = weak.upgrade() {
                    recorder.moved(&event);
                }
            }))
        };
        let _capture = match sticks.then(listen).transpose() {
            Ok(capture) => capture,
            Err(error) => {
                self.running().take();
                return Err(RecordError::Unavailable(error));
            }
        };
        Ok(finished.recv_timeout(timeout).unwrap_or_else(|_| {
            // It may have ended just now: then its outcome is on the way.
            match self.running().take() {
                Some(_) => Outcome::Timeout,
                None => finished.recv().unwrap_or(Outcome::Cancelled),
            }
        }))
    }

    pub fn runs(&self, session: u64) -> bool {
        self.running().as_ref().is_some_and(|r| r.session == session)
    }

    pub fn cancel(&self, session: u64) {
        let mut running = self.running();
        if running.as_ref().is_some_and(|r| r.session == session) {
            finish(&mut running, Outcome::Cancelled);
        }
    }

    /// A key or button of the page's window.
    pub fn input(&self, session: u64, event: &InputEvent) {
        let mut running = self.running();
        let Some(recording) = running.as_mut().filter(|r| r.session == session) else { return };
        let found = match event {
            InputEvent::Key { code, down } => recording.key(code, *down),
            InputEvent::Mouse { button, down: true } => mouse_button(*button).map(|key| (Device::Mouse, key)),
            InputEvent::Wheel { lines } if *lines != 0.0 => {
                Some((Device::Mouse, if *lines > 0.0 { "mwheel_up" } else { "mwheel_down" }))
            }
            _ => None,
        };
        if let Some((device, key)) = found.filter(|(device, _)| recording.wanted.contains(device)) {
            let captured = Captured { device, body: recording.with_modifiers(key), source: None };
            finish(&mut running, Outcome::Captured(captured));
        }
    }

    fn moved(&self, event: &Event) {
        let mut running = self.running();
        let fires = matches!(event.motion, Motion::Press | Motion::Turn { far: true, .. });
        let Some(recording) = running.as_ref().filter(|_| fires) else { return };
        let device = if event.device.is_xinput { Device::Gamepad } else { Device::Joystick };
        if !recording.wanted.contains(&device) {
            return;
        }
        let body = match device {
            Device::Joystick => recording.with_modifiers(&event.input),
            _ => event.input.clone(),
        };
        let captured = Captured { device, body, source: Some(Source::from(&event.device)) };
        finish(&mut running, Outcome::Captured(captured));
    }

    fn running(&self) -> MutexGuard<'_, Option<Recording>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn finish(running: &mut Option<Recording>, outcome: Outcome) {
    if let Some(recording) = running.take() {
        // Nobody waits any more when the time ran out meanwhile.
        let _ = recording.done.send(outcome);
    }
}

impl Recording {
    fn key(&mut self, code: &str, down: bool) -> Option<(Device, &'static str)> {
        let key = keyboard_key(code)?;
        let modifier = ["lalt", "ralt", "lctrl", "rctrl", "lshift", "rshift"].contains(&key);
        match (modifier, down) {
            (false, true) => Some((Device::Keyboard, key)),
            (false, false) => None,
            (true, true) => {
                self.held.push(key);
                self.alone = Some(key);
                None
            }
            (true, false) => {
                self.held.retain(|held| *held != key);
                (self.alone == Some(key)).then_some((Device::Keyboard, key))
            }
        }
    }

    fn with_modifiers(&self, key: &str) -> String {
        self.held.iter().copied().chain([key]).collect::<Vec<_>>().join("+")
    }
}

impl From<&ConnectedDevice> for Source {
    fn from(device: &ConnectedDevice) -> Self {
        let id = device.product;
        Self { id: device.id.clone(), name: device.name.clone(), vendor: id.vendor, product: id.product }
    }
}

pub fn mouse_button(button: u8) -> Option<&'static str> {
    ["mouse1", "mouse3", "mouse2", "mouse4", "mouse5"].get(usize::from(button)).copied()
}

/// The game's name for a key, by its place as browsers name it.
pub fn keyboard_key(code: &str) -> Option<&'static str> {
    const LETTERS: [&str; 26] = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v",
        "w", "x", "y", "z",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const PAD: [&str; 10] = ["np_0", "np_1", "np_2", "np_3", "np_4", "np_5", "np_6", "np_7", "np_8", "np_9"];
    const FUNCTION: [&str; 12] = ["f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12"];
    let digit = |rest: &str| rest.parse::<usize>().ok();
    if let Some(letter) = code.strip_prefix("Key") {
        return LETTERS.into_iter().find(|l| l.eq_ignore_ascii_case(letter));
    }
    if let Some(at) = code.strip_prefix("Digit").and_then(digit) {
        return DIGITS.get(at).copied();
    }
    if let Some(at) = code.strip_prefix("Numpad").and_then(digit) {
        return PAD.get(at).copied();
    }
    if let Some(at) = code.strip_prefix('F').and_then(digit) {
        return FUNCTION.get(at.checked_sub(1)?).copied();
    }
    Some(match code {
        "Escape" => "escape",
        "Tab" => "tab",
        "CapsLock" => "capslock",
        "ShiftLeft" => "lshift",
        "ShiftRight" => "rshift",
        "ControlLeft" => "lctrl",
        "ControlRight" => "rctrl",
        "AltLeft" => "lalt",
        "AltRight" => "ralt",
        "Space" => "space",
        "Enter" => "enter",
        "Backspace" => "backspace",
        "Insert" => "insert",
        "Delete" => "delete",
        "Home" => "home",
        "End" => "end",
        "PageUp" => "pgup",
        "PageDown" => "pgdn",
        "PrintScreen" => "print",
        "ScrollLock" => "scrolllock",
        "Pause" => "pause",
        "NumLock" => "numlock",
        "ArrowUp" => "up",
        "ArrowDown" => "down",
        "ArrowLeft" => "left",
        "ArrowRight" => "right",
        "NumpadDivide" => "np_divide",
        "NumpadMultiply" => "np_multiply",
        "NumpadSubtract" => "np_subtract",
        "NumpadAdd" => "np_add",
        "NumpadDecimal" => "np_period",
        "NumpadEnter" => "np_enter",
        "Minus" => "minus",
        "Equal" => "equals",
        "BracketLeft" => "lbracket",
        "BracketRight" => "rbracket",
        "Backslash" => "backslash",
        "Semicolon" => "semicolon",
        "Quote" => "apostrophe",
        "Comma" => "comma",
        "Period" => "period",
        "Slash" => "slash",
        "IntlBackslash" => "oem_102",
        _ => return None,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::demo::Script;

    const PAGE: u64 = 7;
    const LONG: Duration = Duration::from_secs(20);

    /// Records on `wanted` while `act` runs.
    fn record(wanted: &[Device], timeout: Duration, act: impl FnOnce(&Recorder, &Script)) -> Outcome {
        let script = Arc::new(Script::default());
        let recorder = Recorder::new(script.clone());
        let recording = {
            let (recorder, wanted) = (recorder.clone(), wanted.to_vec());
            std::thread::spawn(move || recorder.record(PAGE, wanted, timeout).unwrap())
        };
        let sticks = wanted.contains(&Device::Joystick) || wanted.contains(&Device::Gamepad);
        while !recorder.runs(PAGE) && !recording.is_finished() || sticks && !script.was_asked() {
            std::thread::yield_now();
        }
        act(&recorder, &script);
        let outcome = recording.join().unwrap();
        assert!(!recorder.runs(PAGE));
        // The devices are let go.
        assert!(!script.is_heard());
        outcome
    }

    fn captured(outcome: Outcome) -> (Device, String) {
        let Outcome::Captured(captured) = outcome else { panic!("{outcome:?}") };
        (captured.device, captured.body)
    }

    fn keys(events: &[(&str, bool)]) -> Outcome {
        record(&[Device::Keyboard, Device::Mouse], LONG, |recorder, _| {
            for (code, down) in events {
                recorder.input(PAGE, &InputEvent::Key { code: (*code).into(), down: *down });
            }
        })
    }

    #[test]
    fn keys_come_with_their_modifiers() {
        let got = keys(&[("Fn", true), ("AltLeft", true), ("KeyF", true), ("KeyG", true)]);
        assert_eq!(captured(got), (Device::Keyboard, "lalt+f".into()));
        // Released before: not part of it. The release of what opened the
        // recording is nothing either.
        let got = keys(&[("Enter", false), ("ShiftLeft", true), ("KeyA", false), ("Numpad1", true)]);
        assert_eq!(captured(got), (Device::Keyboard, "lshift+np_1".into()));
        assert_eq!(captured(keys(&[("Escape", true)])), (Device::Keyboard, "escape".into()));
        assert_eq!(captured(keys(&[("F12", true)])), (Device::Keyboard, "f12".into()));
    }

    #[test]
    fn a_modifier_on_its_own_is_a_key() {
        let got = keys(&[("ControlRight", true), ("ControlRight", false)]);
        assert_eq!(captured(got), (Device::Keyboard, "rctrl".into()));
        let got = keys(&[("ControlLeft", true), ("AltLeft", true), ("AltLeft", false)]);
        assert_eq!(captured(got), (Device::Keyboard, "lctrl+lalt".into()));
    }

    #[test]
    fn the_mouse_counts_when_asked_for() {
        let right = InputEvent::Mouse { button: 2, down: true };
        let got = record(&[Device::Mouse], LONG, |recorder, _| recorder.input(PAGE, &right));
        assert_eq!(captured(got), (Device::Mouse, "mouse2".into()));
        let got = record(&[Device::Keyboard], LONG, |recorder, _| {
            recorder.input(PAGE, &right);
            recorder.input(PAGE, &InputEvent::Wheel { lines: 1.0 });
            recorder.input(PAGE, &InputEvent::Key { code: "KeyQ".into(), down: true });
        });
        assert_eq!(captured(got), (Device::Keyboard, "q".into()));
    }

    #[test]
    fn sticks_and_pads_say_which_they_are() {
        let got = record(&[Device::Joystick], LONG, |recorder, script| {
            recorder.input(PAGE, &InputEvent::Key { code: "AltLeft".into(), down: true });
            script.pad("a", Motion::Press);
            script.stick("button2", Motion::Release);
            script.stick("x", Motion::Turn { value: 0.2, far: false });
            script.stick("button3", Motion::Press);
        });
        let Outcome::Captured(got) = got else { panic!() };
        assert_eq!((got.device, got.body.as_str()), (Device::Joystick, "lalt+button3"));
        assert_eq!(got.source.unwrap().id, "dev-l");
    }

    #[test]
    fn it_ends_by_itself_and_on_request() {
        let nothing = |_: &Recorder, _: &Script| {};
        assert_eq!(record(&[Device::Gamepad], Duration::from_millis(5), nothing), Outcome::Timeout);
        let got = record(&[Device::Keyboard], LONG, |recorder, _| {
            // Another page can neither see nor stop it.
            recorder.input(PAGE + 1, &InputEvent::Key { code: "KeyA".into(), down: true });
            recorder.cancel(PAGE + 1);
            assert!(recorder.runs(PAGE) && !recorder.runs(PAGE + 1));
            recorder.cancel(PAGE);
        });
        assert_eq!(got, Outcome::Cancelled);
    }

    #[test]
    fn one_at_a_time() {
        let script = Arc::new(Script::default());
        let recorder = Recorder::new(script);
        let second = recorder.clone();
        let first = std::thread::spawn(move || second.record(PAGE, vec![Device::Keyboard], LONG).unwrap());
        while !recorder.runs(PAGE) {
            std::thread::yield_now();
        }
        assert!(matches!(recorder.record(1, vec![Device::Mouse], LONG), Err(RecordError::Busy)));
        recorder.cancel(PAGE);
        assert_eq!(first.join().unwrap(), Outcome::Cancelled);
    }
}
