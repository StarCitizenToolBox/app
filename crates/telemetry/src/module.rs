//! The plugins' side: `telemetry`.

use crate::frame::PARTS;
use crate::service::{Pace, Service};
use sctoolbox_plugins::module::{Caller, Capability, ErrorKind, EventSource, HostError, Module, Op, Risk, Sink, Text};
use sctoolbox_plugins::modules::{only_keys, strings};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// What the module needs of the app.
pub trait Desk: Send + Sync {
    /// Asks the user whether plugins may read the game's telemetry, with
    /// `actions` also whether they may trigger some, and sets it up. Returns when
    /// they answered, with whether it is on.
    fn ask(&self, plugin: &str, actions: bool) -> bool;
}

pub struct Telemetry {
    service: Service,
    desk: Arc<dyn Desk>,
    /// Plugins the user said no to, until the app starts again.
    declined: Mutex<Vec<(String, bool)>>,
    /// The press each page used for an action.
    used: Mutex<HashMap<u64, u64>>,
}

#[derive(Deserialize)]
struct Listen {
    parts: Vec<String>,
    /// Milliseconds between two frames at least.
    #[serde(default)]
    interval: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Trigger {
    action: String,
    hold_ms: Option<u32>,
}

/// What a manifest's `telemetry.act` lists, which is all the plugin can trigger.
fn declared(params: &Json) -> Result<Vec<&str>, String> {
    only_keys(params, &["actions"])?;
    let names = strings(params, "actions")?;
    let is_name = |name: &&str| name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    match names.iter().find(|name| !is_name(name)) {
        Some(name) => Err(format!("{name:?} is no name of an action")),
        None => Ok(names),
    }
}

fn act(params: &Json) -> Result<Text, String> {
    // The app has words for them.
    Ok(Text::new("telemetry_act").with("actions", declared(params)?.join(" ")))
}

fn is_declared(caller: &Caller, action: &str) -> bool {
    caller.grants.iter().any(|params| declared(params).is_ok_and(|names| names.contains(&action)))
}

impl Telemetry {
    pub fn new(service: Service, desk: Arc<dyn Desk>) -> Self {
        Self { service, desk, declined: Mutex::default(), used: Mutex::default() }
    }

    fn ask(&self, actions: bool, caller: &Caller) -> Result<bool, HostError> {
        let status = self.service.status();
        if status.enabled && (status.actions || !actions) {
            return Ok(true);
        }
        if !caller.pressed {
            return Err(HostError::denied("only right after the user pressed something"));
        }
        let declined = || self.declined.lock().unwrap_or_else(PoisonError::into_inner);
        let asked = (caller.plugin.clone(), actions);
        if declined().contains(&asked) {
            return Ok(false);
        }
        let yes = self.desk.ask(&caller.plugin, actions);
        if !yes {
            declined().push(asked);
        }
        Ok(yes)
    }

    fn trigger(&self, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let Trigger { action, hold_ms } = read(args)?;
        if !is_declared(caller, &action) {
            return Err(HostError::denied(format!("the manifest doesn't declare the action {action:?}")));
        }
        if !self.service.status().actions {
            return Err(HostError::new(ErrorKind::Unavailable, "the user doesn't let plugins trigger actions"));
        }
        // The player controls each action: one press of theirs, one of the game's.
        let press = caller.press().ok_or_else(|| HostError::denied("only right after the user pressed something"))?;
        let before = self.used.lock().unwrap_or_else(PoisonError::into_inner).insert(caller.session, press);
        if before == Some(press) {
            return Err(HostError::denied("one action for each press of the user"));
        }
        self.service.trigger(action, hold_ms).ok_or_else(unconnected)?.map(Into::into).map_err(HostError::failed)
    }

    /// Those the manifest declares, also what the game doesn't list.
    fn actions(&self, caller: &Caller) -> Result<Json, HostError> {
        let listed = self.service.actions().ok_or_else(unconnected)?.map_err(HostError::failed)?;
        let names = caller.grants.iter().filter_map(|params| declared(params).ok()).flatten();
        let one = |name: &str| {
            let own = listed.iter().find(|own| own.action_name == name);
            let (category, holdable) = own.map(|own| (own.category.as_str(), own.holdable)).unwrap_or_default();
            json!({ "name": name, "available": own.is_some(), "category": category, "holdable": holdable })
        };
        Ok(names.map(one).collect())
    }
}

fn read<T: for<'a> Deserialize<'a>>(args: &Json) -> Result<T, HostError> {
    T::deserialize(args).map_err(|error| HostError::invalid(error.to_string()))
}

fn unconnected() -> HostError {
    HostError::new(ErrorKind::Unavailable, "there is no connection to the game")
}

impl Module for Telemetry {
    fn name(&self) -> &'static str {
        "telemetry"
    }

    fn capabilities(&self) -> Vec<Capability> {
        let reads = |params: &Json| only_keys(params, &[]).map(|()| Text::new("telemetry_read"));
        vec![
            Capability { name: "telemetry.read", describe: reads, risk: |_| Risk::Medium },
            Capability { name: "telemetry.act", describe: act, risk: |_| Risk::High },
        ]
    }

    fn ops(&self) -> &'static [Op] {
        &[
            Op { name: "status", needs: None },
            Op { name: "askToEnable", needs: Some("telemetry.read") },
            Op { name: "askToAct", needs: Some("telemetry.act") },
            Op { name: "actions", needs: Some("telemetry.act") },
            Op { name: "trigger", needs: Some("telemetry.act") },
        ]
    }

    fn events(&self) -> &'static [EventSource] {
        &[
            EventSource { name: "telemetry", needs: Some("telemetry.read"), live: false },
            EventSource { name: "telemetry-status", needs: None, live: false },
        ]
    }

    fn subscribe(&self, name: &str, params: &Json, _: &Caller, sink: Sink) -> Result<Box<dyn Any + Send>, HostError> {
        if name == "telemetry-status" {
            return Ok(Box::new(self.service.watch(move |status| sink.send(json!(status)))));
        }
        let Listen { parts, interval } = read(params)?;
        if let Some(part) = parts.iter().find(|part| !PARTS.contains(&part.as_str())) {
            return Err(HostError::invalid(format!("a frame has no part {part:?}")));
        }
        let pace = Pace::new(Duration::from_millis(interval.min(60_000)));
        let heard = move |frame: &Arc<Map<String, Json>>| {
            let some = |wanted: &dyn Fn(&str) -> bool| -> Json {
                let header = frame.get_key_value("header").into_iter();
                let parts = parts.iter().filter(|part| wanted(part)).filter_map(|part| frame.get_key_value(part));
                header.chain(parts).map(|(name, value)| (name.clone(), value.clone())).collect::<Map<_, _>>().into()
            };
            // Of the rest only the newest counts; what happened has to arrive.
            if frame.contains_key("events") && parts.iter().any(|part| part == "events") {
                sink.send(some(&|part| part == "events"));
            }
            if parts.iter().any(|part| part != "events") && pace.due() {
                sink.latest("frame", some(&|part| part != "events"));
            }
        };
        Ok(Box::new(self.service.listen(Box::new(heard))))
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        match op {
            "status" => Ok(json!(self.service.status())),
            "askToEnable" => self.ask(false, caller).map(Into::into),
            "askToAct" => self.ask(true, caller).map(Into::into),
            "actions" => self.actions(caller),
            _ => self.trigger(args, caller),
        }
    }

    fn close(&self, session: u64) {
        self.used.lock().unwrap_or_else(PoisonError::into_inner).remove(&session);
    }
}
