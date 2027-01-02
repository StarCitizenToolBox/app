//! Hotkeys, and the keys that are pressed for the player.

pub(crate) const VK_SHIFT: u32 = 0x10;
pub(crate) const VK_CONTROL: u32 = 0x11;
pub(crate) const VK_MENU: u32 = 0x12;
pub(crate) const VK_ESCAPE: u32 = 0x1B;
pub(crate) const VK_LWIN: u32 = 0x5B;
pub(crate) const VK_RWIN: u32 = 0x5C;

pub(crate) const SC_LSHIFT: u16 = 0x2A;
pub(crate) const SC_RSHIFT: u16 = 0x36;
pub(crate) const SC_CTRL: u16 = 0x1D;
pub(crate) const SC_ALT: u16 = 0x38;
pub(crate) const SC_ENTER: u16 = 0x1C;
pub(crate) const SC_V: u16 = 0x2F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    /// Windows' virtual-key code.
    pub vk: u32,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

/// Ctrl+Alt+Enter.
impl Default for Hotkey {
    fn default() -> Self {
        Self { vk: 0x0D, ctrl: true, alt: true, shift: false, win: false }
    }
}

impl Hotkey {
    /// A hotkey needs Ctrl, Alt or Win, or is one of F1–F24: anything else
    /// (Enter, letters, Shift+letter …) the popup or plain typing needs.
    pub fn is_valid(&self) -> bool {
        let function_key = (0x70..=0x87).contains(&self.vk);
        self.vk != 0 && !is_modifier_vk(self.vk) && (self.ctrl || self.alt || self.win || function_key)
    }

    /// `Ctrl + Alt + Enter`, as the current keyboard calls the keys.
    pub fn name(&self) -> String {
        let modifiers = [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.win, "Win")];
        let mut parts: Vec<String> = modifiers.iter().filter(|(on, _)| *on).map(|(_, name)| (*name).into()).collect();
        parts.push(key_name(self.vk));
        parts.join(" + ")
    }

    /// In one word, for the hook to read without a lock.
    pub(crate) fn pack(&self) -> u64 {
        (self.vk as u64 & 0xFFFF)
            | (self.ctrl as u64) << 16
            | (self.alt as u64) << 17
            | (self.shift as u64) << 18
            | (self.win as u64) << 19
    }

    pub(crate) fn unpack(v: u64) -> Self {
        Self {
            vk: (v & 0xFFFF) as u32,
            ctrl: v & (1 << 16) != 0,
            alt: v & (1 << 17) != 0,
            shift: v & (1 << 18) != 0,
            win: v & (1 << 19) != 0,
        }
    }
}

fn key_name(vk: u32) -> String {
    match vk {
        0x20 => "Space".into(),
        0x0D => "Enter".into(),
        0x09 => "Tab".into(),
        0x08 => "Backspace".into(),
        0x1B => "Esc".into(),
        0xC0 => "`".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        _ => system_name(vk).unwrap_or_else(|| format!("VK 0x{vk:02X}")),
    }
}

#[cfg(windows)]
fn system_name(vk: u32) -> Option<String> {
    crate::popup::key_name(vk)
}

#[cfg(not(windows))]
fn system_name(vk: u32) -> Option<String> {
    char::from_u32(vk).filter(char::is_ascii_alphanumeric).map(String::from)
}

/// Modifier keys (either side) can't be the main key of a hotkey.
pub(crate) fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        0x10 | 0x11 | 0x12 // SHIFT CONTROL MENU
            | 0x5B | 0x5C // LWIN RWIN
            | 0xA0..=0xA5 // L/R SHIFT CONTROL MENU
    )
}

/// One key going down or up, by its scancode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanKey {
    pub scan: u16,
    pub extended: bool,
    pub up: bool,
}

impl ScanKey {
    fn down(scan: u16, extended: bool) -> Self {
        Self { scan, extended, up: false }
    }

    fn up(scan: u16, extended: bool) -> Self {
        Self { scan, extended, up: true }
    }
}

pub(crate) fn enter_keys() -> [ScanKey; 2] {
    [ScanKey::down(SC_ENTER, false), ScanKey::up(SC_ENTER, false)]
}

/// Ctrl+V. `v_scan_ex` is `MapVirtualKeyExW(VK_V, MAPVK_VK_TO_VSC_EX, ..)` for
/// the game's keyboard layout; one without a V has it where the US layout does.
pub(crate) fn ctrl_v_keys(v_scan_ex: u32) -> [ScanKey; 4] {
    let scan = match (v_scan_ex & 0xFF) as u16 {
        0 => SC_V,
        scan => scan,
    };
    [ScanKey::down(SC_CTRL, false), ScanKey::down(scan, false), ScanKey::up(scan, false), ScanKey::up(SC_CTRL, false)]
}

/// Lets every modifier go, so that the game doesn't take one it last saw
/// pressed (the hotkey's) for still held.
pub(crate) fn release_modifier_keys() -> [ScanKey; 6] {
    [
        ScanKey::up(SC_LSHIFT, false),
        ScanKey::up(SC_RSHIFT, false),
        ScanKey::up(SC_CTRL, false),
        ScanKey::up(SC_CTRL, true),
        ScanKey::up(SC_ALT, false),
        ScanKey::up(SC_ALT, true),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(vk: u32, ctrl: bool, alt: bool, shift: bool, win: bool) -> Hotkey {
        Hotkey { vk, ctrl, alt, shift, win }
    }

    #[test]
    fn a_hotkey_fits_one_word() {
        let hotkey = key(0x20, true, true, false, true);
        assert_eq!(Hotkey::unpack(hotkey.pack()), hotkey);
    }

    #[test]
    fn keys_that_typing_needs_are_no_hotkeys() {
        assert!(Hotkey::default().is_valid());
        assert!(key(0x77, false, false, false, false).is_valid()); // F8
        assert!(!key(0x0D, false, false, false, false).is_valid()); // Enter
        assert!(!key(0x41, false, false, true, false).is_valid()); // Shift+A
        assert!(!key(0x11, true, false, false, false).is_valid()); // Ctrl alone
        assert!(!key(0, true, false, false, false).is_valid());
        assert!(is_modifier_vk(0x10) && is_modifier_vk(0xA3) && !is_modifier_vk(0x20));
    }

    #[test]
    fn names_read_as_on_the_keys() {
        assert_eq!(Hotkey::default().name(), "Ctrl + Alt + Enter");
        assert_eq!(key(0x77, false, false, true, true).name(), "Shift + Win + F8");
    }

    #[test]
    fn pasting_finds_the_v() {
        let expected = [
            ScanKey::down(SC_CTRL, false),
            ScanKey::down(0x2F, false),
            ScanKey::up(0x2F, false),
            ScanKey::up(SC_CTRL, false),
        ];
        assert_eq!(ctrl_v_keys(0x2F), expected);
        assert_eq!(ctrl_v_keys(0), expected);
    }
}
