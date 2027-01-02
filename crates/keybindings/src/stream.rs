//! Inputs as they happen, for a page that shows them: presses, releases and
//! where axes are. The host starts a stream only for a page that has the
//! keyboard, and ends it when that changes; what is held then is forgotten on
//! both sides.

use crate::capture::{self, Hardware, Motion};
use crate::recorder::{Source, keyboard_key, mouse_button};
use sctoolbox_core::keybinding::Device;
use sctoolbox_plugins::module::InputEvent;
use serde::Serialize;
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Smaller moves of an axis are noise; its whole way is 2.
const STEP: f32 = 0.015;
/// A centred axis rarely rests exactly in the middle.
const DEAD: f32 = 0.05;

/// `Some` is a key under which only the latest counts.
pub type Out = Box<dyn Fn(Option<&str>, Json) + Send + Sync>;

/// What the page gets.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Sent<'a> {
    Press(Place<'a>),
    /// Also when the device goes while something on it is held.
    Release(Place<'a>),
    Axis {
        #[serde(flatten)]
        place: Place<'a>,
        /// -1 to 1. Sticks are as their driver has them; on pads up is positive.
        value: f32,
    },
}

#[derive(Serialize)]
struct Place<'a> {
    device: &'static str,
    id: &'a str,
    /// The token's body: `button3`, `hat1_up`, `mouse1`.
    input: &'a str,
    /// The rest is about sticks and pads.
    #[serde(flatten)]
    about: Option<About<'a>>,
}

#[derive(Serialize)]
struct About<'a> {
    name: &'a str,
    vendor: u16,
    product: u16,
}

impl<'a> Place<'a> {
    fn new(device: Device, input: &'a str, source: Option<&'a Source>) -> Self {
        let about = source.map(|s| About { name: &s.name, vendor: s.vendor, product: s.product });
        Self { device: device.xml_name(), id: source.map_or(device.xml_name(), |s| &s.id), input, about }
    }
}

struct Stream {
    session: u64,
    wanted: Vec<Device>,
    out: Out,
    state: Mutex<State>,
}

/// By device id and input.
#[derive(Default)]
struct State {
    held: BTreeSet<(String, String)>,
    axes: BTreeMap<(String, String), f32>,
}

impl Stream {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, key: Option<&str>, sent: &Sent) {
        match serde_json::to_value(sent) {
            Ok(json) => (self.out)(key, json),
            Err(error) => tracing::error!(%error, "an input that is no JSON"),
        }
    }

    fn button(&self, device: Device, input: &str, source: Option<&Source>, down: bool) {
        let sent = Place::new(device, input, source);
        let place = (sent.id.to_owned(), input.to_owned());
        let mut state = self.state();
        // What was held before the stream began has no press to release.
        let changed = if down { state.held.insert(place) } else { state.held.remove(&place) };
        if changed {
            self.send(None, &if down { Sent::Press(sent) } else { Sent::Release(sent) });
        }
    }

    fn turned(&self, device: Device, input: &str, source: &Source, value: f32) {
        let value = if value.abs() < DEAD { 0.0 } else { value };
        let mut state = self.state();
        let last = state.axes.entry((source.id.clone(), input.to_owned())).or_insert(f32::NAN);
        // To the middle and to the ends however small the step.
        let arrives = value != *last && (value == 0.0 || value.abs() >= 1.0);
        if last.is_nan() || arrives || (value - *last).abs() >= STEP {
            *last = value;
            let place = Place::new(device, input, Some(source));
            self.send(Some(&format!("{}/{input}", source.id)), &Sent::Axis { place, value });
        }
    }

    fn gone(&self, device: Device, source: &Source) {
        let mut state = self.state();
        let held: Vec<String> = state.held.iter().filter(|(id, _)| *id == source.id).map(|(_, i)| i.clone()).collect();
        for input in &held {
            self.send(None, &Sent::Release(Place::new(device, input, Some(source))));
        }
        for (_, input) in state.axes.keys().filter(|(id, _)| *id == source.id) {
            let place = Place::new(device, input, Some(source));
            self.send(Some(&format!("{}/{input}", source.id)), &Sent::Axis { place, value: 0.0 });
        }
        state.held.retain(|(id, _)| *id != source.id);
        state.axes.retain(|(id, _), _| *id != source.id);
    }

    fn moved(&self, event: &capture::Event) {
        let device = if event.device.is_xinput { Device::Gamepad } else { Device::Joystick };
        if !self.wanted.contains(&device) {
            return;
        }
        let source = Source::from(&event.device);
        match event.motion {
            Motion::Press => self.button(device, &event.input, Some(&source), true),
            Motion::Release => self.button(device, &event.input, Some(&source), false),
            Motion::Turn { value, .. } => self.turned(device, &event.input, &source, value),
            Motion::Gone => self.gone(device, &source),
        }
    }

    fn input(&self, event: &InputEvent) {
        let (device, input, down) = match event {
            InputEvent::Key { code, down } => (Device::Keyboard, keyboard_key(code), *down),
            InputEvent::Mouse { button, down } => (Device::Mouse, mouse_button(*button), *down),
            InputEvent::Wheel { lines } => {
                let input = if *lines > 0.0 { "mwheel_up" } else { "mwheel_down" };
                if *lines != 0.0 && self.wanted.contains(&Device::Mouse) {
                    // A notch is over at once.
                    self.button(Device::Mouse, input, None, true);
                    self.button(Device::Mouse, input, None, false);
                }
                return;
            }
        };
        if let Some(input) = input.filter(|_| self.wanted.contains(&device)) {
            self.button(device, input, None, down);
        }
    }
}

/// The streams that run.
#[derive(Default)]
pub struct Streams(Mutex<Vec<Arc<Stream>>>);

/// Ends its stream when dropped.
pub struct Running {
    stream: Arc<Stream>,
    all: Arc<Streams>,
    /// Closes the sticks.
    _capture: Option<capture::Capture>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.all.streams().retain(|stream| !Arc::ptr_eq(stream, &self.stream));
    }
}

impl Streams {
    pub fn start(
        self: &Arc<Self>,
        hardware: &dyn Hardware,
        session: u64,
        wanted: Vec<Device>,
        out: Out,
    ) -> anyhow::Result<Running> {
        let sticks = wanted.iter().any(|d| matches!(d, Device::Joystick | Device::Gamepad));
        let stream = Arc::new(Stream { session, wanted, out, state: Mutex::default() });
        let heard = stream.clone();
        let listen = || hardware.listen(Box::new(move |event| heard.moved(&event)));
        let capture = sticks.then(listen).transpose()?;
        self.streams().push(stream.clone());
        Ok(Running { stream, all: self.clone(), _capture: capture })
    }

    /// Whether the keys and mouse buttons of this page are asked for.
    pub fn observes(&self, session: u64) -> bool {
        let by_hand =
            |stream: &Arc<Stream>| stream.wanted.iter().any(|d| matches!(d, Device::Keyboard | Device::Mouse));
        self.streams().iter().any(|stream| stream.session == session && by_hand(stream))
    }

    pub fn input(&self, session: u64, event: &InputEvent) {
        let streams: Vec<_> = self.streams().iter().filter(|stream| stream.session == session).cloned().collect();
        streams.iter().for_each(|stream| stream.input(event));
    }

    fn streams(&self) -> MutexGuard<'_, Vec<Arc<Stream>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::demo::Script;
    use serde_json::json;

    const PAGE: u64 = 3;

    type Heard = Arc<Mutex<Vec<Json>>>;

    fn start(wanted: &[Device]) -> (Arc<Script>, Arc<Streams>, Running, Heard) {
        let (script, streams, heard) = (Arc::new(Script::default()), Arc::new(Streams::default()), Heard::default());
        let out = heard.clone();
        let out: Out = Box::new(move |_, json| out.lock().unwrap().push(json));
        let running = streams.start(&*script, PAGE, wanted.to_vec(), out).unwrap();
        (script, streams, running, heard)
    }

    /// Type, input and value of what came since the last time.
    fn taken(heard: &Heard) -> Vec<String> {
        let all = std::mem::take(&mut *heard.lock().unwrap());
        let text = |e: &Json| {
            let value = e.get("value").map(|v| format!(" {:.2}", v.as_f64().unwrap())).unwrap_or_default();
            format!("{} {}{value}", e["type"].as_str().unwrap(), e["input"].as_str().unwrap_or_default())
        };
        all.iter().map(text).collect()
    }

    #[test]
    fn buttons_say_when_and_where() {
        let (script, _streams, _running, heard) = start(&[Device::Joystick]);
        script.stick("button3", Motion::Release);
        script.stick("button3", Motion::Press);
        script.pad("a", Motion::Press);
        let press = json!({
            "type": "press", "device": "joystick", "input": "button3",
            "id": "dev-l", "name": "VKB-Sim Gladiator NXT L", "vendor": 0x231D, "product": 0x0201,
        });
        // No release without a press, and nothing of a device nobody asked for.
        assert_eq!(*heard.lock().unwrap(), [press]);
        taken(&heard);
        script.stick("button3", Motion::Release);
        assert_eq!(taken(&heard), ["release button3"]);
    }

    #[test]
    fn axes_have_a_dead_zone() {
        let (script, _streams, _running, heard) = start(&[Device::Joystick]);
        let turn = |value| script.stick("x", Motion::Turn { value, far: false });
        [0.02, -0.03, 0.01].into_iter().for_each(turn);
        assert_eq!(taken(&heard), ["axis x 0.00"]);
        [0.3, 0.305, 0.299, 0.32].into_iter().for_each(turn);
        assert_eq!(taken(&heard), ["axis x 0.30", "axis x 0.32"]);
        [0.99, 1.0, 1.0, 0.04].into_iter().for_each(turn);
        assert_eq!(taken(&heard), ["axis x 0.99", "axis x 1.00", "axis x 0.00"]);
    }

    #[test]
    fn unplugging_lets_go() {
        let (script, _streams, _running, heard) = start(&[Device::Joystick, Device::Gamepad]);
        script.stick("button1", Motion::Press);
        script.stick("hat1_up", Motion::Press);
        script.stick("x", Motion::Turn { value: 0.7, far: true });
        script.pad("a", Motion::Press);
        taken(&heard);
        script.stick("", Motion::Gone);
        assert_eq!(taken(&heard), ["release button1", "release hat1_up", "axis x 0.00"]);
        script.pad("a", Motion::Release);
        assert_eq!(taken(&heard), ["release a"]);
    }

    #[test]
    fn keys_and_mouse_of_the_page() {
        let (_script, streams, running, heard) = start(&[Device::Keyboard, Device::Mouse]);
        assert!(streams.observes(PAGE) && !streams.observes(PAGE + 1));
        let key = |down| InputEvent::Key { code: "KeyW".into(), down };
        streams.input(PAGE + 1, &key(true));
        streams.input(PAGE, &key(true));
        streams.input(PAGE, &InputEvent::Mouse { button: 2, down: true });
        streams.input(PAGE, &InputEvent::Wheel { lines: -1.0 });
        streams.input(PAGE, &key(false));
        assert_eq!(taken(&heard), ["press w", "press mouse2", "press mwheel_down", "release mwheel_down", "release w"]);
        drop(running);
        assert!(!streams.observes(PAGE));
        streams.input(PAGE, &key(true));
        assert!(taken(&heard).is_empty());
    }

    #[test]
    fn sticks_alone_leave_the_keys_alone() {
        let (script, streams, running, heard) = start(&[Device::Joystick]);
        assert!(!streams.observes(PAGE));
        drop(running);
        script.stick("button1", Motion::Press);
        assert!(taken(&heard).is_empty());
    }
}
