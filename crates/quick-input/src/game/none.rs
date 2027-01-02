use super::{GameWindow, Keys};

#[derive(Default)]
pub struct Finder;

impl Finder {
    /// Whether a window may be transparent.
    pub fn blends(&mut self) -> bool {
        true
    }

    pub fn find(&mut self) -> Option<GameWindow> {
        None
    }
}

pub struct Watch;

pub fn watch(_keys: Keys, _pressed: impl Fn() + Send + 'static) -> Option<Watch> {
    None
}
