//! What every SCToolBox window shares: theme, icons, language, the nebula,
//! the window frame and the widgets pages are made of.
//!
//! A window is `frame::window(..)` around its content plus an overlay layer;
//! pages take a `&Kit` from [`theme::kit`] and build with [`widgets`]. Kit
//! components (`rune_kit`) work as they are: the kit carries the look.

pub mod code;
pub mod frame;
pub mod i18n;
pub mod icons;
pub mod motion;
pub mod nebula;
pub mod theme;
pub mod widgets;

/// The v3 app's own font, built in: all Chinese, Latin and Cyrillic text is drawn
/// with it on every system. Only characters it lacks come from system fonts.
pub static FONTS: &[&[u8]] = &[include_bytes!("../../../assets/SourceHanSansCN-Regular.otf")];
pub const FAMILIES: (&str, &str) = ("Source Han Sans CN", "ui-monospace");

/// How text is drawn: on Windows as the system is set, usually with ClearType.
/// Hinting on Linux would move the characters of a Chinese line up and down.
pub const TEXT: rune::FontSmoothing =
    if cfg!(target_os = "linux") { rune::FontSmoothing::WindfoilChromium } else { rune::FontSmoothing::System };
