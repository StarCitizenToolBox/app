//! What the game tells about itself while it runs, for plugins: its telemetry
//! service, through the client of the official Star Citizen SDK.
//!
//! It is off until the user turns it on, for all plugins at once. Then there is
//! a connection to the game on this computer for as long as a plugin listens,
//! and nothing else.

mod frame;
mod module;
mod secret;
mod service;
mod setup;

pub use frame::{PARTS, descriptor, short};
pub use module::{Desk, Telemetry};
pub use service::{Connection, Guard, Service, Status, is_passphrase};
pub use setup::{allows_actions, new_passphrase, passphrase_in};
pub use setup::{with_actions, with_telemetry, without_actions, without_telemetry};
