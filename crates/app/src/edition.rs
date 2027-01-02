//! Whether this is a beta: every build is one, unless it is made for a final
//! version with the feature `stable`. And whether it is MSE or DEV.

pub use sctoolbox_core::edition::{is_store, mark, user_agent};
use sctoolbox_plugins::Channel;

/// The plugins' channel this program keeps to, whatever was chosen. A beta has
/// those of the beta channel; started with `--stable` it is as a final version.
pub fn only_channel() -> Option<Channel> {
    let stable = cfg!(feature = "stable") || std::env::args().any(|arg| arg == "--stable");
    (!stable).then_some(Channel::Beta)
}

/// The program's name with the edition, for where both may be side by side:
/// shortcuts and messages of the system. The installer uses the same.
pub fn name() -> String {
    format!("{}{}", sctoolbox_ui::i18n::t::common::app_name(), mark())
}

/// Each edition may run once.
pub fn instance(id: &str) -> String {
    if is_store() { format!("{id}.mse") } else { id.into() }
}
