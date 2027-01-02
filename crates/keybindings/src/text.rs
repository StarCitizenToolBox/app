//! What inputs are called. The words come from the page in its language, so
//! that searching finds what it shows; what is printed on a key is the same in
//! all of them.

use sctoolbox_core::keybinding::{Action, Device, Input};
use serde::Deserialize;

/// Words and templates, as `Button {number}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Names {
    pub left_mouse: String,
    pub right_mouse: String,
    pub middle_mouse: String,
    pub wheel_up: String,
    pub wheel_down: String,
    /// `{number}`
    pub mouse_button: String,
    /// `{axis}`
    pub mouse_axis: String,
    /// `{number}`
    pub button: String,
    /// `{number}`, `{direction}`
    pub hat: String,
    /// `{number}`
    pub slider: String,
    /// `{axis}`
    pub rotation: String,
    /// `{axis}`
    pub axis: String,
    pub dpad: String,
    pub left_stick: String,
    pub right_stick: String,
}

impl Names {
    /// The whole input; a stick's carries the stick: `JS2 · Button 3`, or what
    /// `stick` calls it.
    pub fn input(&self, input: &Input, stick: impl Fn(u32) -> Option<String>) -> String {
        let body = self.body(input);
        if input.device != Device::Joystick {
            return body;
        }
        let stick = stick(input.instance).filter(|name| !name.trim().is_empty());
        format!("{} · {body}", stick.unwrap_or_else(|| format!("JS{}", input.instance)))
    }

    /// Without the stick: `LAlt + F`, `Button 3`.
    pub fn body(&self, input: &Input) -> String {
        let modifiers = input.modifiers().iter().map(|m| modifier(input.device, m));
        modifiers.chain([self.key(input.device, input.key())]).collect::<Vec<_>>().join(" + ")
    }

    fn key(&self, device: Device, key: &str) -> String {
        let is_mouse = || ["mouse", "mwheel_", "maxis_"].iter().any(|prefix| key.starts_with(prefix));
        match device {
            Device::Keyboard if !is_mouse() => keyboard_key(key),
            Device::Keyboard | Device::Mouse => self.mouse_key(key),
            Device::Joystick => self.stick_key(key),
            Device::Gamepad => self.pad_key(key),
        }
    }

    fn mouse_key(&self, key: &str) -> String {
        let name = match key {
            "mouse1" => &self.left_mouse,
            "mouse2" => &self.right_mouse,
            "mouse3" => &self.middle_mouse,
            "mwheel_up" => &self.wheel_up,
            "mwheel_down" => &self.wheel_down,
            _ => match (key.strip_prefix("maxis_"), number(key, "mouse")) {
                (Some(axis), _) => return fill(&self.mouse_axis, &[("axis", &axis.to_uppercase())]),
                (None, Some(number)) => return fill(&self.mouse_button, &[("number", number)]),
                (None, None) => key,
            },
        };
        name.to_owned()
    }

    fn stick_key(&self, key: &str) -> String {
        if let Some(number) = number(key, "button") {
            return fill(&self.button, &[("number", number)]);
        }
        if let Some(number) = number(key, "slider") {
            return fill(&self.slider, &[("number", number)]);
        }
        if let Some((hat, direction)) = key.split_once('_')
            && let Some(hat) = number(hat, "hat")
        {
            return fill(&self.hat, &[("number", hat), ("direction", arrow(direction).unwrap_or(direction))]);
        }
        match (key.strip_prefix("rot"), key.len()) {
            (Some(axis), 4) => fill(&self.rotation, &[("axis", &axis.to_uppercase())]),
            (None, 1) => fill(&self.axis, &[("axis", &key.to_uppercase())]),
            _ => key.to_owned(),
        }
    }

    fn pad_key(&self, key: &str) -> String {
        if let Some(name) = pad_name(key) {
            return name.to_owned();
        }
        let parts = [("thumbl", &self.left_stick), ("thumbr", &self.right_stick), ("dpad", &self.dpad)];
        let part = parts.iter().find_map(|(prefix, name)| {
            let way = key.strip_prefix(prefix)?;
            let way = way.strip_prefix('_').unwrap_or(way);
            let way = match way {
                "x" => "X",
                "y" => "Y",
                other => arrow(other)?,
            };
            Some(format!("{name} {way}"))
        });
        part.unwrap_or_else(|| key.to_uppercase())
    }
}

pub fn modifier(device: Device, name: &str) -> String {
    match device {
        Device::Gamepad => pad_name(name).unwrap_or(name).to_owned(),
        _ => keyboard_key(name),
    }
}

fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let put = |text: String, (name, value): &(&str, &str)| text.replace(&format!("{{{name}}}"), value);
    values.iter().fold(template.to_owned(), put)
}

fn arrow(direction: &str) -> Option<&'static str> {
    Some(match direction {
        "up" => "↑",
        "down" => "↓",
        "left" => "←",
        "right" => "→",
        _ => return None,
    })
}

fn keyboard_key(key: &str) -> String {
    let name = match key {
        "lalt" => "LAlt",
        "ralt" => "RAlt",
        "lshift" => "LShift",
        "rshift" => "RShift",
        "lctrl" => "LCtrl",
        "rctrl" => "RCtrl",
        "space" => "Space",
        "enter" => "Enter",
        "escape" => "Esc",
        "tab" => "Tab",
        "backspace" => "Backspace",
        "capslock" => "CapsLock",
        "insert" => "Insert",
        "delete" => "Delete",
        "home" => "Home",
        "end" => "End",
        "pgup" => "PgUp",
        "pgdn" => "PgDn",
        "print" => "PrtSc",
        "scrolllock" => "ScrLk",
        "pause" => "Pause",
        "numlock" => "NumLock",
        "minus" => "-",
        "underline" => "_",
        "equals" => "=",
        "semicolon" => ";",
        "colon" => ":",
        "apostrophe" => "'",
        "lbracket" => "[",
        "rbracket" => "]",
        "backslash" => "\\",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "oem_102" => "OEM 102",
        "np_divide" => "Num /",
        "np_multiply" => "Num *",
        "np_subtract" => "Num -",
        "np_add" => "Num +",
        "np_period" => "Num .",
        "np_enter" => "Num Enter",
        _ => match (arrow(key), key.strip_prefix("np_")) {
            (Some(arrow), _) => arrow,
            (None, Some(digit)) => return format!("Num {digit}"),
            (None, None) => return key.to_uppercase(),
        },
    };
    name.to_owned()
}

/// `3` of `button3`.
fn number<'a>(key: &'a str, prefix: &str) -> Option<&'a str> {
    key.strip_prefix(prefix).filter(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn pad_name(key: &str) -> Option<&'static str> {
    Some(match key {
        "shoulderl" => "LB",
        "shoulderr" => "RB",
        "triggerl_btn" | "triggerl" => "LT",
        "triggerr_btn" | "triggerr" => "RT",
        "triggerl_r_btn" => "LT + RT",
        "thumbl" => "L3",
        "thumbr" => "R3",
        "back" => "Back",
        "start" => "Start",
        _ => return None,
    })
}

/// The modes the game has, in its order.
pub const MODES: [&str; 18] = [
    "press",
    "press_quicker",
    "delayed_press",
    "delayed_press_quicker",
    "delayed_press_medium",
    "delayed_press_long",
    "tap",
    "tap_quicker",
    "double_tap",
    "double_tap_nonblocking",
    "hold",
    "hold_no_retrigger",
    "delayed_hold",
    "delayed_hold_long",
    "delayed_hold_no_retrigger",
    "hold_toggle",
    "smart_toggle",
    "all",
];

/// What an axis has in place of a mode.
pub const AXIS: &str = "axis";

/// The mode's id; `action` matters without one, as axes have none.
pub fn mode(mode: Option<&str>, action: &Action) -> Option<String> {
    let only_axes = || !action.defaults.is_empty() && action.defaults.values().all(Input::is_axis);
    let axis = || (action.option_group.is_some() || only_axes()).then_some(AXIS);
    mode.or_else(axis).map(str::to_owned)
}
