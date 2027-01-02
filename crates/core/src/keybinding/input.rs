//! Input tokens: `kb1_lalt+f`, `mo1_mouse1`, `js2_button3`.
//!
//! `<prefix><instance>_<body>`, where body is `(modifier "+")* key` and a
//! single space means "unbound on purpose". defaultProfile.xml stores bodies
//! without the prefix; the player's files always carry it.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Device {
    Keyboard,
    Mouse,
    Joystick,
    Gamepad,
}

impl Device {
    pub const ALL: [Self; 4] = [Self::Keyboard, Self::Mouse, Self::Joystick, Self::Gamepad];

    pub fn prefix(self) -> &'static str {
        match self {
            Self::Keyboard => "kb",
            Self::Mouse => "mo",
            Self::Joystick => "js",
            Self::Gamepad => "gp",
        }
    }

    /// Its name as an XML attribute and element.
    pub fn xml_name(self) -> &'static str {
        match self {
            Self::Keyboard => "keyboard",
            Self::Mouse => "mouse",
            Self::Joystick => "joystick",
            Self::Gamepad => "gamepad",
        }
    }

    pub fn from_xml_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.xml_name() == name)
    }

    /// Keys that count as modifiers, in the order they are written back.
    pub fn modifiers(self) -> &'static [&'static str] {
        match self {
            Self::Gamepad => &["shoulderl"],
            _ => &["lalt", "ralt", "lctrl", "rctrl", "lshift", "rshift"],
        }
    }
}

pub(super) fn is_mouse_key(key: &str) -> bool {
    matches!(key, "mouse1" | "mouse2" | "mouse3" | "mouse4" | "mouse5")
        || matches!(key, "mwheel_up" | "mwheel_down" | "mwheel_left" | "mwheel_right")
        || matches!(key, "maxis_x" | "maxis_y" | "maxis_z")
}

/// Equal inputs are the same physical press.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Input {
    pub device: Device,
    pub instance: u32,
    /// Sorted.
    modifiers: Vec<String>,
    /// Empty: unbound on purpose.
    key: String,
}

impl Input {
    pub fn unbound(device: Device, instance: u32) -> Self {
        Self { device, instance, modifiers: Vec::new(), key: String::new() }
    }

    /// A token with its prefix. `None` when it is none the game knows.
    pub fn parse(raw: &str) -> Option<Self> {
        let (head, body) = raw.split_once('_')?;
        let digits = head.trim_start_matches(|c: char| !c.is_ascii_digit());
        let device = match head[..head.len() - digits.len()].to_ascii_lowercase().as_str() {
            "kb" => Device::Keyboard,
            "mo" | "mouse" => Device::Mouse,
            "js" => Device::Joystick,
            "gp" => Device::Gamepad,
            _ => return None,
        };
        let instance = if digits.is_empty() { 1 } else { digits.parse().ok()? };
        Some(Self::parse_body(device, body, instance))
    }

    /// A body as in defaultProfile.xml. Blank means unbound.
    pub fn parse_body(device: Device, body: &str, instance: u32) -> Self {
        let body = body.trim().to_lowercase();
        let mut parts: Vec<String> = body.split('+').filter(|p| !p.is_empty()).map(str::to_owned).collect();
        if parts.is_empty() {
            return Self::unbound(device, instance);
        }
        // The last part that is no modifier: the defaults also have `f5+lalt`.
        let known = device.modifiers();
        let rank = |part: &String| known.iter().position(|m| m == part).unwrap_or(known.len());
        let at = parts.iter().rposition(|p| rank(p) == known.len()).unwrap_or(parts.len() - 1);
        let key = parts.remove(at);
        parts.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
        Self { device, instance, modifiers: parts, key }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn modifiers(&self) -> &[String] {
        &self.modifiers
    }

    pub fn is_unbound(&self) -> bool {
        self.key.is_empty()
    }

    pub fn is_axis(&self) -> bool {
        let key = self.key.as_str();
        match self.device {
            Device::Keyboard => false,
            Device::Mouse => key.starts_with("maxis_"),
            Device::Joystick => {
                matches!(key, "x" | "y" | "z" | "rotx" | "roty" | "rotz" | "slider1" | "slider2")
            }
            Device::Gamepad => {
                matches!(key, "thumblx" | "thumbly" | "thumbrx" | "thumbry" | "triggerl" | "triggerr")
            }
        }
    }

    pub(super) fn on(self, device: Device) -> Self {
        Self { device, ..self }
    }
}

/// The token as the player's files have it.
impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}_", self.device.prefix(), self.instance)?;
        for modifier in &self.modifiers {
            write!(f, "{modifier}+")?;
        }
        f.write_str(if self.is_unbound() { " " } else { &self.key })
    }
}

/// A stick's USB identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProductId {
    pub vendor: u16,
    pub product: u16,
}

const PRODUCT_TAIL: &str = "-0000-0000-0000-504944564944}";

/// From `" VKB-Sim Gladiator NXT R   {0200231D-0000-0000-0000-504944564944}"`:
/// product, vendor and "PIDVID" in ASCII.
pub fn product_id(product: &str) -> Option<ProductId> {
    let head = &product[..product.find(PRODUCT_TAIL)?];
    let ids = head.get(head.rfind('{')? + 1..)?;
    if ids.len() != 8 || !ids.is_ascii() {
        return None;
    }
    let hex = |part: &str| u16::from_str_radix(part, 16).ok();
    Some(ProductId { product: hex(&ids[..4])?, vendor: hex(&ids[4..])? })
}

/// The name without the trailing `{GUID}`.
pub fn product_name(product: &str) -> &str {
    let trimmed = product.trim();
    let name = trimmed.strip_suffix('}').and_then(|rest| rest.rfind('{').map(|at| &rest[..at]));
    name.unwrap_or(trimmed).trim()
}

/// What the game writes for a stick.
pub fn build_product(name: &str, id: ProductId) -> String {
    format!(" {name}  {{{:04X}{:04X}{PRODUCT_TAIL}", id.product, id.vendor)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn input(raw: &str) -> Input {
        Input::parse(raw).unwrap()
    }

    #[test]
    fn parses_prefixed_tokens() {
        let i = input("kb1_lalt+f");
        assert_eq!((i.device, i.modifiers(), i.key()), (Device::Keyboard, &["lalt".to_string()][..], "f"));
        assert_eq!(i.to_string(), "kb1_lalt+f");
        assert_eq!((input("js2_button13").device, input("js2_button13").instance), (Device::Joystick, 2));
        assert_eq!(input("mo1_mwheel_up").device, Device::Mouse);
        assert_eq!(input("mouse1_mouse2").to_string(), "mo1_mouse2");
        assert_eq!(input("gp1_shoulderl+thumbly").modifiers(), ["shoulderl"]);
        assert_eq!(input("js_button1").instance, 1);
        for bad in ["", "xx1_a", "button3", "1_a", "js1b_a"] {
            assert_eq!(Input::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_explicit_unbind_keeps_its_space() {
        assert!(input("js1_ ").is_unbound());
        assert_eq!(input("js1_ ").to_string(), "js1_ ");
    }

    #[test]
    fn modifiers_come_first_whatever_their_order() {
        let body = |b| Input::parse_body(Device::Keyboard, b, 1);
        assert_eq!(body("u+lshift").key(), "u");
        assert_eq!(body("f5+lalt").to_string(), "kb1_lalt+f5");
        assert_eq!(body("lctrl").key(), "lctrl");
        assert_eq!(input("kb1_lshift+lalt+x"), input("kb1_lalt+lshift+x"));
        assert_ne!(input("js1_button1"), input("js2_button1"));
    }

    #[test]
    fn product_strings() {
        let product = " VKB-Sim Gladiator NXT R   {0200231D-0000-0000-0000-504944564944}";
        assert_eq!(product_id(product), Some(ProductId { vendor: 0x231D, product: 0x0200 }));
        assert_eq!(product_name(product), "VKB-Sim Gladiator NXT R");
        let id = ProductId { vendor: 0x044F, product: 0xB10A };
        assert_eq!(product_id(&build_product("X", id)), Some(id));
        assert_eq!(product_id("Keyboard  {6F1D2B61-D5A0-11CF-BFC7-444553540000}"), None);
        assert_eq!(product_id("摇杆 {摇杆23-0000-0000-0000-504944564944}"), None);
    }
}
