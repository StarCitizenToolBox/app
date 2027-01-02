//! Plugins: TypeScript programs from the plugin repository that add a page,
//! background work, or both.
//!
//! * A plugin comes as one signed [`package`]; its [`manifest`] names
//!   everything it may do, and is part of what is signed.
//! * The user agrees to that list before it is installed, and again when an
//!   update asks for more ([`store`]).
//! * It runs in a sandbox on a thread of its own ([`session`]) that can reach
//!   nothing but [`modules`], which check every call against the manifest.
//! * It describes its page as data ([`tree`]); the app draws it.
//!
//! New native abilities are [`module::Module`]s, given to [`store::Config`].

pub mod canvas;
pub mod catalogue;
mod checked;
pub mod download;
mod drawing;
pub mod fonts;
pub mod kept;
pub mod locale;
pub mod manifest;
pub mod module;
pub mod modules;
pub mod native;
pub mod package;
pub mod pictures;
pub mod places;
pub mod server;
pub mod session;
pub mod signing;
pub mod store;
pub mod style;
mod subscriptions;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tree;
mod wasm;

pub use manifest::Channel;
pub use module::{
    Caller, Capability, ErrorKind, EventSource, HostError, InputEvent, Module, Op, Risk, Sink, Text, Value,
};
pub use session::{Session, State, Stop};
pub use store::Plugins;
