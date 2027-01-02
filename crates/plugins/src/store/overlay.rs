//! Overlays: a plugin's second page, which the app draws over the game's
//! window. Here is which of them are on, and what the plugin's scripts can ask
//! and say; where the picture goes is the app's business, which looks at
//! [`Plugins::overlays`] whenever [`super::Config::changed`] is called.

use super::shared::{Link, Listeners};
use super::{Kind, Plugins, lock};
use crate::module::{Caller, Capability, EventSource, HostError, Module, Op, Risk, Sink, Text};
use crate::modules::only_keys;
use crate::session::{Session, State};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

/// What the user turned on, in `plugins.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct On {
    /// Its window stays between pictures, for programs that record it.
    pub recordable: bool,
}

/// An overlay that should run.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub plugin: String,
    /// Shown without the game as well, for now.
    pub preview: bool,
    pub recordable: bool,
}

/// For the list of plugins: one that has an overlay.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayItem {
    pub on: bool,
    /// Why it stopped by itself.
    pub failed: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Game {
    #[default]
    None,
    /// Its window is there, and another one in front or it is minimized.
    Behind,
    Front,
}

/// What the app knows about the place all overlays share.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Screen {
    pub game: Game,
    /// The room of the overlay, in points.
    pub size: (f32, f32),
    /// It can be seen right now, if there is anything in it.
    pub shown: bool,
    /// Why this system can't show any.
    pub problem: Option<String>,
}

#[derive(Default)]
pub(super) struct Overlays {
    sessions: Mutex<HashMap<String, Weak<Session>>>,
    previews: Mutex<HashMap<String, Weak<Session>>>,
    failed: Mutex<HashMap<String, String>>,
    screen: Mutex<Screen>,
    listeners: Listeners,
}

impl Overlays {
    pub fn stop(&self, plugin: &str) {
        lock(&self.previews).remove(plugin);
        lock(&self.failed).remove(plugin);
        let session = lock(&self.sessions).remove(plugin).and_then(|session| session.upgrade());
        if let Some(session) = session {
            session.close();
        }
    }

    pub fn running(&self) -> Vec<(String, Arc<Session>)> {
        let sessions = lock(&self.sessions);
        sessions.iter().filter_map(|(id, session)| Some((id.clone(), session.upgrade()?))).collect()
    }

    pub(super) fn session(&self, plugin: &str) -> Option<Arc<Session>> {
        lock(&self.sessions).get(plugin).and_then(Weak::upgrade).filter(|session| runs(session))
    }

    fn previews(&self, plugin: &str) -> bool {
        lock(&self.previews).get(plugin).and_then(Weak::upgrade).is_some_and(|page| runs(&page))
    }
}

pub(super) fn runs(session: &Session) -> bool {
    matches!(session.state(), State::Starting | State::Running)
}

impl Plugins {
    /// The overlays that should run now.
    pub fn overlays(&self) -> Vec<Overlay> {
        let all: Vec<(String, Option<On>)> =
            lock(&self.0.saved).plugins.iter().map(|(id, record)| (id.clone(), record.overlay)).collect();
        let overlays = &self.0.overlays;
        let wanted = all.into_iter().filter_map(|(plugin, on)| {
            let preview = overlays.previews(&plugin);
            let wanted = (on.is_some() || preview) && !lock(&overlays.failed).contains_key(&plugin);
            let may = || self.ready(&plugin).is_ok_and(|(package, _)| package.manifest.overlay.is_some());
            let recordable = on.unwrap_or_default().recordable;
            (wanted && may()).then_some(Overlay { plugin, preview, recordable })
        });
        wanted.collect()
    }

    /// Starts an overlay's script; the one that runs already, if any. It ends
    /// when the last handle is dropped.
    pub fn overlay(&self, id: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Arc<Session>, String> {
        if let Some(session) = self.0.overlays.session(id) {
            return Ok(session);
        }
        let session = Arc::new(self.start(id, OVERLAY, Kind::Overlay, wake)?);
        lock(&self.0.overlays.sessions).insert(id.into(), Arc::downgrade(&session));
        Ok(session)
    }

    /// Its script ended by itself: it stays off until the user turns it on
    /// again or the app starts anew.
    pub fn overlay_failed(&self, id: &str, why: String) {
        tracing::warn!(plugin = id, why, "a plugin's overlay ended");
        lock(&self.0.overlays.failed).insert(id.into(), why);
        self.overlay_told(Some(id));
        self.changed();
    }

    /// For the user, who ends it in the app's own list.
    pub fn stop_overlay(&self, id: &str) -> std::io::Result<()> {
        self.0.overlays.stop(id);
        self.turn_overlay(id, None)
    }

    /// The game came or went, or the overlay got another size.
    pub fn set_screen(&self, screen: Screen) {
        let before = std::mem::replace(&mut *lock(&self.0.overlays.screen), screen.clone());
        if before != screen {
            self.overlay_told(None);
        }
    }

    /// What an overlay can count on before it is shown.
    pub(super) fn overlay_size(&self) -> [f32; 2] {
        let (width, height) = lock(&self.0.overlays.screen).size;
        if width > 0.0 && height > 0.0 { [width, height] } else { [1920.0, 1080.0] }
    }

    pub(super) fn overlay_item(&self, id: &str, on: Option<On>) -> OverlayItem {
        OverlayItem { on: on.is_some(), failed: lock(&self.0.overlays.failed).get(id).cloned() }
    }

    fn turn_overlay(&self, id: &str, on: Option<On>) -> std::io::Result<()> {
        let same = lock(&self.0.saved).plugins.get(id).is_some_and(|record| record.overlay == on);
        if !same {
            self.save(|saved| {
                if let Some(record) = saved.plugins.get_mut(id) {
                    record.overlay = on;
                }
            })?;
        }
        self.overlay_told(Some(id));
        self.changed();
        Ok(())
    }

    fn overlay_state(&self, id: &str) -> Json {
        let on = lock(&self.0.saved).plugins.get(id).and_then(|record| record.overlay);
        let overlays = &self.0.overlays;
        let screen = lock(&overlays.screen).clone();
        let preview = overlays.previews(id);
        let problem = lock(&overlays.failed).get(id).cloned().or(screen.problem);
        let (width, height) = screen.size;
        json!({
            "on": on.is_some(), "recordable": on.unwrap_or_default().recordable, "preview": preview,
            "game": screen.game, "width": width.round(), "height": height.round(),
            "shown": screen.shown && (on.is_some() && screen.game == Game::Front || preview), "problem": problem,
        })
    }

    /// Tells who listens: one plugin, or all of them.
    fn overlay_told(&self, plugin: Option<&str>) {
        self.0.overlays.listeners.tell(plugin, |own| self.overlay_state(own));
    }
}

/// The name of its script among the plugin's.
pub(super) const OVERLAY: &str = "overlay";

/// `overlay.*`, for the scripts.
pub(super) struct OverlayModule(pub Link);

const SHOW: Option<&str> = Some("overlay.show");

impl Module for OverlayModule {
    fn name(&self) -> &'static str {
        OVERLAY
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "overlay.show",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("overlay_show"))
            },
            risk: |_| Risk::Medium,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[
            Op { name: "start", needs: SHOW },
            Op { name: "stop", needs: SHOW },
            Op { name: "state", needs: SHOW },
            Op { name: "preview", needs: SHOW },
        ]
    }

    fn events(&self) -> &'static [EventSource] {
        &[EventSource { name: OVERLAY, needs: SHOW, live: false }]
    }

    fn subscribe(
        &self,
        _name: &str,
        _params: &Json,
        caller: &Caller,
        sink: Sink,
    ) -> Result<Box<dyn Any + Send>, HostError> {
        let store = self.0.store()?;
        let state = store.overlay_state(&caller.plugin);
        Ok(store.0.overlays.listeners.add(&caller.plugin, sink, state))
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let (store, plugin) = (self.0.store()?, caller.plugin.as_str());
        let has = store.ready(plugin).is_ok_and(|(package, _)| package.manifest.overlay.is_some());
        if !has {
            return Err(HostError::invalid("the manifest has no overlay"));
        }
        let page = lock(&store.0.pages).get(plugin).and_then(Weak::upgrade).filter(|page| page.id() == caller.session);
        match op {
            "start" => {
                let on = lock(&store.0.saved).plugins.get(plugin).is_some_and(|record| record.overlay.is_some());
                let failed = lock(&store.0.overlays.failed).contains_key(plugin);
                // What lies over everything is there because the user wants it.
                if (!on || failed) && !caller.pressed {
                    return Err(HostError::denied("an overlay starts when the user presses something"));
                }
                if failed {
                    store.0.overlays.stop(plugin);
                }
                let recordable = args["recordable"].as_bool().unwrap_or_default();
                store.turn_overlay(plugin, Some(On { recordable })).map_err(HostError::failed)?;
            }
            "stop" => store.turn_overlay(plugin, None).map_err(HostError::failed)?,
            "preview" => {
                let page = page.ok_or_else(|| HostError::invalid("only the plugin's page shows a preview"))?;
                if args["on"].as_bool().unwrap_or_default() {
                    if !caller.pressed {
                        return Err(HostError::denied("a preview starts when the user presses something"));
                    }
                    lock(&store.0.overlays.failed).remove(plugin);
                    lock(&store.0.overlays.previews).insert(plugin.into(), Arc::downgrade(&page));
                } else {
                    lock(&store.0.overlays.previews).remove(plugin);
                }
                store.overlay_told(Some(plugin));
                store.changed();
            }
            _ => {}
        }
        Ok(store.overlay_state(plugin))
    }
}
