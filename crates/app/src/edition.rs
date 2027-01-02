//! Whether this is a beta. Every build is one, unless it is made for a final
//! version with the feature `stable`.

use sctoolbox_plugins::Channel;

/// The plugins' channel this program keeps to, whatever was chosen. A beta has
/// those of the beta channel; started with `--stable` it is as a final version.
pub fn only_channel() -> Option<Channel> {
    let stable = cfg!(feature = "stable") || std::env::args().any(|arg| arg == "--stable");
    (!stable).then_some(Channel::Beta)
}
