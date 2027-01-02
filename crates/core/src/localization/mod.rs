//! Community translations of the game: which there are, what is installed,
//! and how one gets into the game's folder.

mod advanced;
mod archive;
mod chat;
mod config;
mod dictionary;
mod ini;
mod status;
pub mod target;
mod vehicles;
mod version;

pub use advanced::{Advanced, Class, Mode, class_name};
pub(crate) use archive::read_members;
pub use archive::{custom_text, read_archive};
pub use chat::{Encoded, encode};
pub use dictionary::{Dictionary, Entry, Side};
pub use ini::{Content, Extension, InputMethod};
pub use status::{ExtensionUpdate, Installation, Installed, Status, extension_updates};
pub use vehicles::{Vehicle, number_vehicles, vehicles};
pub use version::{Channel, Language, Version, offered};

#[cfg(test)]
pub(crate) mod testing {
    pub use super::archive::tests::write_archive;
}
