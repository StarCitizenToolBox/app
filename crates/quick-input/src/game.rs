//! The game's window, for what lies over it: where it is, and whether it is in
//! front. Only what every program can ask the window system; the game's process
//! is never opened.

#[cfg_attr(windows, path = "game/windows.rs")]
#[cfg_attr(target_os = "linux", path = "game/linux.rs")]
#[cfg_attr(not(any(windows, target_os = "linux")), path = "game/none.rs")]
mod system;

pub use system::{Finder, Watch, watch};

/// In the window system's pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Area {
    /// How many pixels are in both.
    pub fn shared(self, other: Self) -> i64 {
        let length = |a: i32, a_length: i32, b: i32, b_length: i32| {
            i64::from((a + a_length).min(b + b_length) - a.max(b)).max(0)
        };
        length(self.x, self.width, other.x, other.width) * length(self.y, self.height, other.y, other.height)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameWindow {
    /// Without the frame.
    pub area: Area,
    pub front: bool,
    /// The monitor most of it is on, where pixels are counted another way than
    /// by who draws over it (Xwayland): its name and place.
    pub monitor: Option<(String, Area)>,
}

/// The window's title is the game's name, maybe with more behind it.
fn is_title(title: &str) -> bool {
    let name = "star citizen";
    let start: String = title.trim().chars().take(name.len()).collect();
    start.eq_ignore_ascii_case(name) && !title.trim().chars().nth(name.len()).is_some_and(char::is_alphanumeric)
}

/// Keys that count when exactly these are held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keys {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Windows' virtual key code.
    pub key: u16,
}

/// The virtual key code of a letter, a digit or `F8`.
pub fn key_code(name: &str) -> Option<u16> {
    let function = name.strip_prefix('F').and_then(|number| number.parse::<u16>().ok());
    match function {
        Some(number) if (1..=24).contains(&number) => Some(0x6F + number),
        _ => name
            .bytes()
            .next()
            .filter(|c| name.len() == 1 && c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        for good in ["Star Citizen", "Star Citizen ", "STAR CITIZEN - 4.4", "Star Citizen (PTU)"] {
            assert!(is_title(good), "{good}");
        }
        for bad in ["", "Star", "Star Citizens", "RSI Launcher", "My Star Citizen", "星际公民"] {
            assert!(!is_title(bad), "{bad}");
        }
    }

    #[test]
    fn what_two_areas_share() {
        let area = |x, y, width, height| Area { x, y, width, height };
        let (screen, game) = (area(0, 0, 100, 50), area(90, 40, 20, 20));
        assert_eq!((screen.shared(game), game.shared(screen), screen.shared(area(100, 0, 9, 9))), (100, 100, 0));
    }

    #[test]
    fn codes() {
        let codes = ["F8", "F", "A", "z", "7", "F0", "", "AB"].map(key_code);
        assert_eq!(codes, [Some(0x77), Some(0x46), Some(0x41), Some(0x5A), Some(0x37), None, None, None]);
    }
}
