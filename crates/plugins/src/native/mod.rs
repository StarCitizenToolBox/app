//! The abilities that belong to no domain: files, the network, the system.

mod cpu;
mod drive;
mod files;
mod hotkey;
mod net;
mod repair;
mod small;
mod storage;
mod system;

pub use files::Files;
pub use net::{Http, Net, Opened, Request, Response, Web};
pub(crate) use net::{follow, host_allowed};
pub use repair::{Repair, mark_anti_cheat};
pub use small::{AppEvents, Clipboard, ElevateModule, Game, Links, Messages, Notify, Pins, Shell};
pub use storage::Storage;
pub(crate) use storage::plugin_data;
pub use system::{Registry, System};

use crate::modules::Modules;
use crate::places::{Elevate, SharedApp};
use hotkey::Hotkey;
use std::path::Path;
use std::sync::Arc;

/// Everything of this crate, except for [`Shell`]. `data` is where plugins' own files go.
pub fn modules(
    app: &SharedApp,
    data: &Path,
    http: Arc<dyn Http>,
    elevate: Arc<dyn Elevate>,
    events: &AppEvents,
) -> Modules {
    Modules::default()
        .with(Messages(app.clone(), events.clone()))
        .with(Storage::new(data))
        .with(Game(app.clone()))
        .with(Files::new(app.clone(), elevate.clone(), data))
        .with(Net(http))
        .with(System)
        .with(Registry)
        .with(Repair(app.clone(), elevate.clone()))
        .with(ElevateModule(elevate))
        .with(Notify(app.clone()))
        .with(Clipboard(app.clone()))
        .with(Links(app.clone()))
        .with(Hotkey(app.clone()))
}
