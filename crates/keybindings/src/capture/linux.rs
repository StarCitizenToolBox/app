//! evdev. The desktop's user may read sticks and pads without further setup
//! (udev's `uaccess`).
//!
//! What the numbers mean depends on how Wine hands a device to the game. From
//! the sources of Wine 12.0-rc3 (`winebus.sys`), SDL and the kernel
//! (`hid-input.c`), none of it tried with the game:
//!
//! - Wine passes the raw HID device on for VKB, Virpil, some of Thrustmaster's
//!   and Winwing's devices, and everything that calls itself neither joystick
//!   nor gamepad. The game then sees the HID usages, as on Windows, and so do
//!   we: the kernel's codes follow them, one slider is ABS_THROTTLE and thereby
//!   `slider1`.
//! - Every other device goes through SDL. Buttons are counted in the order of
//!   their codes: the same numbers unless the device leaves some out. Axes are
//!   counted too, and called X, Y, Z, RX, RY, RZ, Slider, Dial by position. A
//!   stick with X, Y and RZ then has its twist on `z` in the game, and on
//!   `rotz` here.
//!
//! What evdev doesn't have and can't be recorded: buttons above 80, and, but
//! for the few devices with a quirk in the kernel, a second slider, dial or hat
//! of the same kind. `/dev/hidraw*` has them, where the user may read it.
//!
//! Open: whether the game numbers axes by DirectInput's order or by usage,
//! what Proton changes about all this, and what a player set in Wine's registry
//! (`EnableHidraw`, `DisableHidraw`, `Enable SDL`).

use super::logic::{
    AxisDetector, HatDirection, HatPosition, HatTracker, USAGE_X, assign_axis_names, button_token, hat_token,
    stable_device_id,
};
use super::{Listening, Motion};
use anyhow::{Result, bail};
use evdev::{AbsInfo, AbsoluteAxisCode, Device, EventSummary, KeyCode, PropType};
use sctoolbox_core::keybinding::{ConnectedDevice, ProductId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const RESCAN: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(5);

const BTN_MISC: u16 = 0x100;
const BTN_JOYSTICK: u16 = 0x120;
const BTN_GAMEPAD: u16 = 0x130;
const BTN_TRIGGER_HAPPY: u16 = 0x2C0;
const SONY: u16 = 0x054C;

pub fn connected() -> Result<Vec<ConnectedDevice>> {
    let devices: Vec<_> = controllers().map(|(_, device)| about(&device)).collect();
    if devices.is_empty() && has_unreadable_joystick() {
        bail!("a joystick is connected, but this user may not read /dev/input");
    }
    Ok(devices)
}

pub fn listen(listening: Arc<Listening>) -> Result<()> {
    let thread = std::thread::Builder::new().name("controllers".into());
    thread.spawn(move || read_all(&listening))?;
    Ok(())
}

/// Wine's processes are named after the program.
pub fn is_running(name: &str) -> bool {
    let processes = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    // The kernel keeps 15 bytes of a name.
    let short = &name[..name.len().min(15)];
    processes
        .filter_map(|process| std::fs::read_to_string(process.path().join("comm")).ok())
        .any(|comm| comm.trim_end() == short)
}

fn controllers() -> impl Iterator<Item = (PathBuf, Device)> {
    evdev::enumerate().filter(|(_, device)| is_controller(device))
}

fn is_controller(device: &Device) -> bool {
    if device.properties().contains(PropType::ACCELEROMETER) {
        return false;
    }
    let keys = device.supported_keys();
    let button = |k: KeyCode| (BTN_JOYSTICK..BTN_JOYSTICK + 0x20).contains(&k.0) || k.0 >= BTN_TRIGGER_HAPPY;
    if keys.is_some_and(|keys| keys.iter().any(button)) {
        return true;
    }
    // Pedals have axes only; so do tablets, but those can be touched.
    let only_buttons = keys.is_none_or(|keys| keys.iter().all(|k| (BTN_MISC..BTN_MISC + 0x10).contains(&k.0)));
    let axes = device.supported_absolute_axes();
    only_buttons && axes.is_some_and(|axes| axes.iter().any(|a| a.0 <= AbsoluteAxisCode::ABS_WHEEL.0))
}

fn has_unreadable_joystick() -> bool {
    let links = std::fs::read_dir("/dev/input/by-path").into_iter().flatten().flatten();
    links
        .filter(|link| link.file_name().to_string_lossy().ends_with("-event-joystick"))
        .any(|link| std::fs::File::open(link.path()).is_err())
}

fn about(device: &Device) -> ConnectedDevice {
    let id = device.input_id();
    let name = device.name().unwrap_or_default().trim();
    let place = device.physical_path().unwrap_or_default();
    let serial = device.unique_name().unwrap_or_default();
    let (vendor, product) = (id.vendor(), id.product());
    ConnectedDevice {
        id: stable_device_id(&format!("{place}#{serial}#{vendor:04x}#{product:04x}")),
        name: if name.is_empty() { format!("{vendor:04X}:{product:04X}") } else { name.to_owned() },
        product: ProductId { vendor, product },
        // Wine shows the game an XInput pad for these.
        is_xinput: device.supported_keys().is_some_and(|keys| keys.contains(KeyCode(BTN_GAMEPAD))),
    }
}

fn read_all(listening: &Listening) {
    let mut open: Vec<(PathBuf, Device, Reader)> = Vec::new();
    let mut scanned: Option<Instant> = None;
    while listening.goes_on() {
        if scanned.is_none_or(|at| at.elapsed() >= RESCAN) {
            scanned = Some(Instant::now());
            for (path, device) in controllers() {
                if open.iter().any(|(known, ..)| *known == path) {
                    continue;
                }
                match device.set_nonblocking(true).and_then(|()| Reader::new(&device)) {
                    Ok(reader) => open.push((path, device, reader)),
                    Err(error) => tracing::warn!(%error, path = %path.display(), "controller not read"),
                }
            }
        }
        open.retain_mut(|(path, device, reader)| {
            let events = match device.fetch_events() {
                Ok(events) => events,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(error) => {
                    tracing::info!(%error, path = %path.display(), "controller gone");
                    listening.emit(&reader.device, "", Motion::Gone);
                    return false;
                }
            };
            for event in events {
                let moved = match event.destructure() {
                    EventSummary::Key(_, key, value) => reader.key(key.0, value).into_iter().collect(),
                    EventSummary::AbsoluteAxis(_, axis, value) => reader.axis(axis.0, value),
                    _ => Vec::new(),
                };
                for (input, motion) in moved {
                    listening.emit(&reader.device, input, motion);
                }
            }
            true
        });
        std::thread::sleep(POLL);
    }
}

enum Axis {
    Plain {
        name: String,
        detector: AxisDetector,
        /// Up is negative to the kernel, positive to XInput.
        flipped: bool,
    },
    /// A pad's trigger counts as a button.
    Trigger { token: &'static str, half: i32, down: bool },
    /// Its index, and whether this is the horizontal part.
    Hat(usize, bool),
}

#[derive(Default)]
struct Hat {
    x: i32,
    y: i32,
    tracker: HatTracker,
}

/// What a device's codes mean, and where its axes are.
struct Reader {
    device: ConnectedDevice,
    axes: HashMap<u16, Axis>,
    hats: [Hat; 4],
}

impl Reader {
    fn new(device: &Device) -> std::io::Result<Self> {
        let about = about(device);
        let axes: Vec<(u16, AbsInfo)> = device.get_absinfo()?.map(|(axis, info)| (axis.0, info)).collect();
        Ok(Self::with_axes(about, &axes))
    }

    fn with_axes(device: ConnectedDevice, axes: &[(u16, AbsInfo)]) -> Self {
        let is_plain = |code: u16| code <= AbsoluteAxisCode::ABS_WHEEL.0;
        let plain = || axes.iter().filter(move |(code, _)| is_plain(*code));
        // ABS_X to ABS_WHEEL follow the HID usages X to Wheel.
        let usages: Vec<u16> = plain().map(|(code, _)| USAGE_X + code).collect();
        let names = if device.is_xinput { Vec::new() } else { assign_axis_names(&usages) };
        let detector = |info: &AbsInfo| {
            let mut detector = AxisDetector::new(info.minimum().into(), info.maximum().into());
            detector.set_rest(info.value().into());
            detector
        };
        let mut known = HashMap::new();
        for ((code, info), name) in plain().zip(names) {
            if let Some(name) = name {
                known.insert(*code, Axis::Plain { name, detector: detector(info), flipped: false });
            }
        }
        if device.is_xinput {
            let stick = |name: &str, info| Axis::Plain {
                name: name.into(),
                detector: detector(info),
                flipped: name.ends_with('y'),
            };
            for (code, info) in plain() {
                let axis = match AbsoluteAxisCode(*code) {
                    AbsoluteAxisCode::ABS_X => stick("thumblx", info),
                    AbsoluteAxisCode::ABS_Y => stick("thumbly", info),
                    AbsoluteAxisCode::ABS_RX => stick("thumbrx", info),
                    AbsoluteAxisCode::ABS_RY => stick("thumbry", info),
                    AbsoluteAxisCode::ABS_Z => trigger("triggerl_btn", info),
                    AbsoluteAxisCode::ABS_RZ => trigger("triggerr_btn", info),
                    _ => continue,
                };
                known.insert(*code, axis);
            }
        }
        let mut hats = <[Hat; 4]>::default();
        let first = AbsoluteAxisCode::ABS_HAT0X.0;
        for (code, info) in axes.iter().filter(|(code, _)| (first..first + 8).contains(code)) {
            let (index, horizontal) = (usize::from((code - first) / 2), (code - first).is_multiple_of(2));
            let hat = &mut hats[index];
            *if horizontal { &mut hat.x } else { &mut hat.y } = info.value();
            known.insert(*code, Axis::Hat(index, horizontal));
        }
        for hat in &mut hats {
            hat.tracker.feed(position(hat.x, hat.y));
        }
        Self { device, axes: known, hats }
    }

    fn key(&self, code: u16, value: i32) -> Option<(String, Motion)> {
        let motion = match value {
            0 => Motion::Release,
            1 => Motion::Press,
            _ => return None,
        };
        let token = if self.device.is_xinput {
            pad_button(code, self.device.product.vendor)?.to_owned()
        } else {
            button_token(button_number(code)?)
        };
        Some((token, motion))
    }

    fn axis(&mut self, code: u16, value: i32) -> Vec<(String, Motion)> {
        let Some(axis) = self.axes.get_mut(&code) else { return Vec::new() };
        match axis {
            Axis::Plain { name, detector, flipped } => {
                let moved = detector.turn(value.into()).map(|(value, far)| {
                    let value = if *flipped { -value } else { value };
                    (name.clone(), Motion::Turn { value, far })
                });
                moved.into_iter().collect()
            }
            Axis::Trigger { token, half, down } => {
                let now = value > *half;
                let changed = std::mem::replace(down, now) != now;
                let motion = if now { Motion::Press } else { Motion::Release };
                changed.then(|| ((*token).to_owned(), motion)).into_iter().collect()
            }
            Axis::Hat(index, horizontal) => {
                let hat = &mut self.hats[*index];
                *if *horizontal { &mut hat.x } else { &mut hat.y } = value;
                let change = hat.tracker.feed(position(hat.x, hat.y));
                let token = |direction: HatDirection| {
                    if self.device.is_xinput {
                        format!("dpad_{}", direction.token())
                    } else {
                        hat_token(*index as u32 + 1, direction)
                    }
                };
                let released = change.released.map(|direction| (token(direction), Motion::Release));
                let pressed = change.pressed.map(|direction| (token(direction), Motion::Press));
                released.into_iter().chain(pressed).collect()
            }
        }
    }
}

fn trigger(token: &'static str, info: &AbsInfo) -> Axis {
    let half = info.minimum() + (info.maximum() - info.minimum()) / 2;
    Axis::Trigger { token, half, down: info.value() > half }
}

fn position(x: i32, y: i32) -> HatPosition {
    match (x.signum(), y.signum()) {
        (0, 0) => HatPosition::Center,
        (0, -1) => HatPosition::Cardinal(HatDirection::Up),
        (0, _) => HatPosition::Cardinal(HatDirection::Down),
        (-1, 0) => HatPosition::Cardinal(HatDirection::Left),
        (_, 0) => HatPosition::Cardinal(HatDirection::Right),
        _ => HatPosition::Diagonal,
    }
}

/// The HID button number a code stands for (`hid-input.c` in the kernel).
fn button_number(code: u16) -> Option<u16> {
    match code {
        BTN_MISC..0x110 => Some(code - BTN_MISC + 1),
        BTN_JOYSTICK..BTN_GAMEPAD => Some(code - BTN_JOYSTICK + 1),
        BTN_TRIGGER_HAPPY..0x300 => Some(code - BTN_TRIGGER_HAPPY + 17),
        _ => None,
    }
}

fn pad_button(code: u16, vendor: u16) -> Option<&'static str> {
    Some(match KeyCode(code) {
        KeyCode::BTN_SOUTH => "a",
        KeyCode::BTN_EAST => "b",
        // Microsoft's driver has X in the north; Sony's goes by position.
        KeyCode::BTN_NORTH => {
            if vendor == SONY {
                "y"
            } else {
                "x"
            }
        }
        KeyCode::BTN_WEST => {
            if vendor == SONY {
                "x"
            } else {
                "y"
            }
        }
        KeyCode::BTN_TL => "shoulderl",
        KeyCode::BTN_TR => "shoulderr",
        KeyCode::BTN_SELECT => "back",
        KeyCode::BTN_START => "start",
        KeyCode::BTN_THUMBL => "thumbl",
        KeyCode::BTN_THUMBR => "thumbr",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{Event, Hardware, System};
    use super::*;
    use crate::demo::{key, turn, virtual_stick};
    use std::sync::mpsc;

    fn device(is_xinput: bool, vendor: u16) -> ConnectedDevice {
        let product = ProductId { vendor, product: 1 };
        ConnectedDevice { id: "x".into(), name: "x".into(), product, is_xinput }
    }

    fn axis(code: AbsoluteAxisCode, value: i32, min: i32, max: i32) -> (u16, AbsInfo) {
        (code.0, AbsInfo::new(value, min, max, 0, 0, 0))
    }

    /// What fires a recording.
    fn fired(moved: Vec<(String, Motion)>) -> Vec<String> {
        let fires = |motion| matches!(motion, Motion::Press | Motion::Turn { far: true, .. });
        moved.into_iter().filter(|(_, motion)| fires(*motion)).map(|(input, _)| input).collect()
    }

    #[test]
    fn sticks_speak_the_games_tokens() {
        let axes = [
            axis(AbsoluteAxisCode::ABS_X, 512, 0, 1023),
            axis(AbsoluteAxisCode::ABS_RZ, 512, 0, 1023),
            axis(AbsoluteAxisCode::ABS_THROTTLE, 0, 0, 1023),
            axis(AbsoluteAxisCode::ABS_RUDDER, 0, 0, 1023),
            axis(AbsoluteAxisCode::ABS_HAT1X, 0, -1, 1),
            axis(AbsoluteAxisCode::ABS_HAT1Y, 0, -1, 1),
        ];
        let mut stick = Reader::with_axes(device(false, 0x231D), &axes);
        assert_eq!(stick.key(0x120, 1), Some(("button1".into(), Motion::Press)));
        assert_eq!(stick.key(0x12F, 0), Some(("button16".into(), Motion::Release)));
        assert_eq!(stick.key(0x2C0, 1), Some(("button17".into(), Motion::Press)));
        assert_eq!(stick.key(0x120, 2), None);
        assert!(matches!(stick.axis(0, 600)[..], [(_, Motion::Turn { far: false, .. })]));
        assert_eq!(stick.axis(0, 1023), [("x".into(), Motion::Turn { value: 1.0, far: true })]);
        assert_eq!(fired(stick.axis(5, 0)), ["rotz"]);
        assert_eq!(fired(stick.axis(6, 900)), ["slider1"]);
        assert_eq!(fired(stick.axis(7, 900)), ["slider2"]);
        // Diagonals on the way are no direction of their own.
        assert_eq!(stick.axis(0x13, -1), [("hat2_up".into(), Motion::Press)]);
        assert_eq!(stick.axis(0x12, 1), []);
        let turned = [("hat2_up".into(), Motion::Release), ("hat2_right".into(), Motion::Press)];
        assert_eq!(stick.axis(0x13, 0), turned);
        assert_eq!(stick.axis(0x12, 0), [("hat2_right".into(), Motion::Release)]);
    }

    #[test]
    fn pads_speak_like_xinput() {
        let axes = [
            axis(AbsoluteAxisCode::ABS_X, 0, -32768, 32767),
            axis(AbsoluteAxisCode::ABS_Y, 0, -32768, 32767),
            axis(AbsoluteAxisCode::ABS_Z, 0, 0, 255),
            axis(AbsoluteAxisCode::ABS_HAT0Y, 0, -1, 1),
        ];
        let mut pad = Reader::with_axes(device(true, 0x045E), &axes);
        assert_eq!(pad.key(0x130, 1), Some(("a".into(), Motion::Press)));
        assert_eq!(pad.key(0x133, 1), Some(("x".into(), Motion::Press)));
        assert_eq!(fired(pad.axis(0, -30000)), ["thumblx"]);
        // Up.
        assert_eq!(pad.axis(1, -32768), [("thumbly".into(), Motion::Turn { value: 1.0, far: true })]);
        assert_eq!(pad.axis(2, 100), []);
        assert_eq!(pad.axis(2, 200), [("triggerl_btn".into(), Motion::Press)]);
        assert_eq!(pad.axis(2, 20), [("triggerl_btn".into(), Motion::Release)]);
        assert_eq!(pad.axis(0x11, 1), [("dpad_down".into(), Motion::Press)]);
        assert_eq!(Reader::with_axes(device(true, SONY), &axes).key(0x133, 1).unwrap().0, "y");
    }

    /// Makes a stick with uinput and reads it back. Needs /dev/uinput:
    /// `cargo test -p sctoolbox-keybindings virtual_stick -- --ignored`
    #[test]
    #[ignore = "creates a virtual input device"]
    fn a_virtual_stick_is_heard() {
        const NAME: &str = "SCToolBox test stick";
        let mut stick = virtual_stick(NAME);
        let found = System.connected().unwrap();
        let ours = found.iter().find(|d| d.name == NAME).unwrap();
        assert_eq!((ours.product, ours.is_xinput), (ProductId { vendor: 0x231D, product: 0x0200 }, false));

        let (sender, events) = mpsc::channel();
        let ours = move |event: Event| {
            if event.device.name == NAME {
                drop(sender.send(event));
            }
        };
        let capture = System.listen(Box::new(ours)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        for event in [key(0x122, 1), key(0x122, 0), key(0x2C1, 1), turn(0, 1023)] {
            stick.emit(&[event]).unwrap();
        }
        let next = || {
            let event = events.recv_timeout(Duration::from_secs(1)).unwrap();
            (event.input, event.motion)
        };
        let heard: Vec<_> = (0..4).map(|_| next()).collect();
        let expected = [
            ("button3".to_owned(), Motion::Press),
            ("button3".to_owned(), Motion::Release),
            ("button18".to_owned(), Motion::Press),
            ("x".to_owned(), Motion::Turn { value: 1.0, far: true }),
        ];
        assert_eq!(heard, expected);
        // Unplugged.
        drop(stick);
        assert_eq!(next(), (String::new(), Motion::Gone));
        drop(capture);
    }
}
