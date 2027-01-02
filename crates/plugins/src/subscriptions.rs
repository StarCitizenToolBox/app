//! What a script listens to. The host keeps the subscriptions: it starts and
//! ends the sources, collects their events until the next frame, and lets
//! those about the user's input through only while the page has the keyboard.

use crate::ErrorKind;
use crate::manifest::Right;
use crate::module::{Caller, EventSource, HostError, Module, Sink};
use crate::modules::{Modules, text};
use serde_json::{Value as Json, json};
use std::any::Any;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const MAX_SUBSCRIPTIONS: usize = 16;
/// Events that have to arrive, waiting for the script. Beyond it, they are
/// dropped and the script is told to start over.
const MAX_WAITING: usize = 4_096;

type Guard = Box<dyn Any + Send>;
pub(crate) type MakeCaller = Arc<dyn Fn(u64, Vec<Json>) -> Caller + Send + Sync>;

/// Whether the script gets what an ability reads, at this moment.
pub(crate) type Hears = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub(crate) struct Subscriptions(Arc<Inner>);

struct Inner {
    entries: Mutex<BTreeMap<u64, Entry>>,
    /// Somebody was told that there is something to fetch.
    told: AtomicBool,
    tell: Box<dyn Fn() + Send + Sync>,
    hears: Hears,
}

struct Entry {
    source: &'static EventSource,
    module: Arc<dyn Module>,
    params: Json,
    caller: Arc<Caller>,
    guard: Option<Guard>,
    /// Of this run of the source: events of an earlier one don't count.
    active: Arc<AtomicBool>,
    events: Vec<Json>,
    latest: BTreeMap<String, Json>,
}

impl Inner {
    fn entries(&self) -> MutexGuard<'_, BTreeMap<u64, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tell(&self) {
        if !self.told.swap(true, Ordering::AcqRel) {
            (self.tell)();
        }
    }

    fn sink(self: &Arc<Self>, id: u64, needs: Option<&'static str>, active: &Arc<AtomicBool>) -> Sink {
        let (inner, active) = (Arc::downgrade(self), active.clone());
        Sink(Arc::new(move |key, event| {
            let Some(inner) = inner.upgrade() else { return };
            if needs.is_some_and(|needs| !(inner.hears)(needs)) {
                return;
            }
            {
                let mut entries = inner.entries();
                // Checked under the lock: after a pause nothing gets in.
                let Some(entry) = entries.get_mut(&id).filter(|_| active.load(Ordering::Acquire)) else { return };
                match key {
                    Some(key) if entry.latest.len() < 1_000 || entry.latest.contains_key(&key) => {
                        entry.latest.insert(key, event);
                    }
                    Some(_) => return,
                    None => entry.events.push(event),
                }
                if entry.events.len() > MAX_WAITING {
                    entry.start_over();
                }
            }
            inner.tell();
        }))
    }

    /// Starts a source, or starts it again. Blocks.
    fn start(self: &Arc<Self>, id: u64) -> Result<(), HostError> {
        let active = Arc::new(AtomicBool::new(true));
        let (module, source, params, caller) = {
            let mut entries = self.entries();
            let Some(entry) = entries.get_mut(&id) else { return Ok(()) };
            entry.active.store(false, Ordering::Release);
            entry.active = active.clone();
            (entry.module.clone(), entry.source, entry.params.clone(), entry.caller.clone())
        };
        let guard = module.subscribe(source.name, &params, &caller, self.sink(id, source.needs, &active))?;
        let mut entries = self.entries();
        // It may have been paused or ended meanwhile; then the guard goes, when
        // the lock is free again.
        let late = match entries.get_mut(&id) {
            Some(entry) if active.load(Ordering::Acquire) => entry.guard.replace(guard),
            _ => Some(guard),
        };
        drop(entries);
        drop(late);
        Ok(())
    }
}

impl Entry {
    /// Nothing is pressed any more, as far as the script knows.
    fn start_over(&mut self) {
        self.latest.clear();
        self.events.clear();
        self.events.push(json!({ "type": "reset" }));
    }

    fn pause(&mut self) -> Option<Guard> {
        self.active.store(false, Ordering::Release);
        self.guard.take()
    }
}

/// Ending a source may wait for a device's thread.
fn let_go(guards: Vec<Guard>) {
    if !guards.is_empty() {
        std::thread::spawn(move || drop(guards));
    }
}

impl Subscriptions {
    /// `tell` is called when there is something to [`Self::take`].
    pub(crate) fn new(hears: Hears, tell: impl Fn() + Send + Sync + 'static) -> Self {
        let inner = Inner { entries: Mutex::default(), told: AtomicBool::new(false), tell: Box::new(tell), hears };
        Self(Arc::new(inner))
    }

    /// `events.on`: `id` is the script's own number for it.
    pub(crate) fn add(
        &self,
        args: &Json,
        modules: &Modules,
        rights: &[Right],
        caller: &MakeCaller,
        is_page: bool,
        focused: bool,
    ) -> Result<Json, HostError> {
        let id = args["id"].as_u64().ok_or_else(|| HostError::invalid("a subscription has a number"))?;
        let name = text(args, "name")?;
        let (module, source, grants) = modules.source(name, rights)?;
        if source.live && !is_page {
            return Err(HostError::denied(format!("{name} is only for a page, not for a worker")));
        }
        {
            let mut entries = self.0.entries();
            if entries.contains_key(&id) {
                return Err(HostError::invalid("that number is taken"));
            }
            if entries.len() >= MAX_SUBSCRIPTIONS {
                return Err(HostError::new(ErrorKind::Limit, "too many subscriptions"));
            }
            let (params, caller) = (args["options"].clone(), Arc::new(caller(0, grants)));
            let (active, latest) = (Arc::default(), BTreeMap::new());
            let entry = Entry { source, module, params, caller, guard: None, active, events: Vec::new(), latest };
            entries.insert(id, entry);
        }
        // One about input waits for the page to have the keyboard. It is tried
        // at once all the same, so that the script hears what is wrong.
        let started = self.0.start(id);
        if started.is_err() {
            self.remove(id);
        } else if source.live && !focused {
            self.pause(&[id]);
        }
        started.map(|()| Json::Null)
    }

    pub(crate) fn remove(&self, id: u64) {
        let gone = self.0.entries().remove(&id);
        let_go(gone.and_then(|mut entry| entry.pause()).into_iter().collect());
    }

    fn pause(&self, ids: &[u64]) {
        let mut guards = Vec::new();
        for (_, entry) in self.0.entries().iter_mut().filter(|(id, _)| ids.contains(id)) {
            guards.extend(entry.pause());
            entry.start_over();
        }
        let_go(guards);
        self.0.tell();
    }

    fn live(&self) -> Vec<u64> {
        self.0.entries().iter().filter(|(_, entry)| entry.source.live).map(|(id, _)| *id).collect()
    }

    pub(crate) fn focus(&self, focused: bool) {
        let live = self.live();
        if live.is_empty() {
            return;
        }
        if !focused {
            return self.pause(&live);
        }
        let inner = self.0.clone();
        std::thread::spawn(move || {
            for id in live {
                if let Err(error) = inner.start(id) {
                    tracing::warn!(%error, "a plugin's event source didn't start again");
                }
            }
        });
    }

    /// Whether the page is told what the user does right now.
    pub(crate) fn listening(&self) -> bool {
        self.0.entries().values().any(|entry| entry.source.live && entry.active.load(Ordering::Acquire))
    }

    pub(crate) fn take(&self) -> Vec<Json> {
        self.0.told.store(false, Ordering::Release);
        let mut entries = self.0.entries();
        let waiting = entries.iter_mut().filter(|(_, entry)| !entry.events.is_empty() || !entry.latest.is_empty());
        let taken = waiting.map(|(id, entry)| {
            let mut batch = std::mem::take(&mut entry.events);
            batch.extend(std::mem::take(&mut entry.latest).into_values());
            json!({ "id": id, "batch": batch })
        });
        taken.collect()
    }

    pub(crate) fn end(&self) {
        let entries = std::mem::take(&mut *self.0.entries());
        let_go(entries.into_values().filter_map(|mut entry| entry.pause()).collect());
    }
}
