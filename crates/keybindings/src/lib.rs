//! The native half of the keybindings plugin: what the game binds and what the
//! player changed, and what a device sends, once or as it happens. Two modules, each behind
//! capabilities of its own.

pub mod capture;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod demo;
mod editor;
mod module;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod page;
mod recorder;
mod stream;
pub mod text;

pub use editor::VERSION;
pub use module::{App, Input, Keybindings};
