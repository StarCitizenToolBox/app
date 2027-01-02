//! What the store's own modules have in common.

use super::{Inner, Plugins, lock};
use crate::module::{ErrorKind, HostError, Sink};
use serde_json::Value as Json;
use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// The way from a module back to the store it belongs to.
#[derive(Clone, Default)]
pub(super) struct Link(Arc<OnceLock<Weak<Inner>>>);

impl Link {
    /// Once, when the store is there.
    pub fn set(&self, store: &Arc<Inner>) {
        let _ = self.0.set(Arc::downgrade(store));
    }

    pub fn store(&self) -> Result<Plugins, HostError> {
        let gone = || HostError::new(ErrorKind::Unavailable, "the app is closing");
        self.0.get().and_then(Weak::upgrade).map(Plugins).ok_or_else(gone)
    }
}

type Listener = (u64, String, Sink);

/// The plugins' scripts that want to know how something of theirs is.
#[derive(Clone, Default)]
pub(super) struct Listeners(Arc<Mutex<Vec<Listener>>>);

struct Listening(Listeners, u64);

impl Drop for Listening {
    fn drop(&mut self) {
        lock(&self.0.0).retain(|(id, ..)| *id != self.1);
    }
}

impl Listeners {
    /// How it is now comes first: nobody has to ask as well.
    pub fn add(&self, plugin: &str, sink: Sink, now: Json) -> Box<dyn Any + Send> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        sink.latest("state", now);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        lock(&self.0).push((id, plugin.into(), sink));
        Box::new(Listening(self.clone(), id))
    }

    /// Tells those of one plugin, or of all, how it is for each.
    pub fn tell(&self, plugin: Option<&str>, state: impl Fn(&str) -> Json) {
        let listeners = lock(&self.0).clone();
        for (_, own, sink) in listeners.iter().filter(|(_, own, _)| plugin.is_none_or(|plugin| plugin == own)) {
            sink.latest("state", state(own));
        }
    }
}
