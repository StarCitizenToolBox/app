//! Modules with an operation or two.

use super::net::{check_hosts, host_allowed};
use crate::kept::Content;
use crate::module::{Caller, Capability, ErrorKind, EventSource, HostError, Module, Op, Risk, Sink, Text};
use crate::modules::{only_keys, strings, text};
use crate::places::{Elevate, SharedApp};
use serde_json::{Value as Json, json};
use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// What happens in the app, for whoever listens with `listen`.
#[derive(Clone, Default)]
pub struct AppEvents(Arc<Mutex<Vec<Listener>>>);

/// Its number, and the name of what it listens to.
type Listener = (u64, &'static str, Sink);

impl AppEvents {
    pub fn emit(&self, name: &str, event: &Json) {
        let listeners = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        listeners.iter().filter(|(_, own, _)| *own == name).for_each(|(.., sink)| sink.send(event.clone()));
    }
}

struct Listening(AppEvents, u64);

impl Drop for Listening {
    fn drop(&mut self) {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|(id, ..)| *id != self.1);
    }
}

/// `app.toast` and the app's events. `app.sleep` is the engine's.
pub struct Messages(pub SharedApp, pub AppEvents);

impl Module for Messages {
    fn name(&self) -> &'static str {
        "app"
    }

    fn capabilities(&self) -> Vec<Capability> {
        Vec::new()
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "toast", needs: None }]
    }

    fn events(&self) -> &'static [EventSource] {
        &[
            EventSource { name: "locale", needs: None, live: false },
            EventSource { name: "install-changed", needs: Some("game.info"), live: false },
            EventSource { name: "game-log-changed", needs: Some("game.info"), live: false },
        ]
    }

    fn subscribe(
        &self,
        name: &str,
        _params: &Json,
        _caller: &Caller,
        sink: Sink,
    ) -> Result<Box<dyn Any + Send>, HostError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let source = self.events().iter().find(|source| source.name == name);
        let source = source.ok_or_else(|| HostError::invalid(format!("there are no events {name:?}")))?;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.1.0.lock().unwrap_or_else(PoisonError::into_inner).push((id, source.name, sink));
        Ok(Box::new(Listening(self.1.clone(), id)))
    }

    fn call(&self, _op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let message: String = text(args, "message")?.chars().take(300).collect();
        self.0.toast(&caller.plugin, &message, args["tone"].as_str().unwrap_or("normal"));
        Ok(Json::Null)
    }
}

pub struct Game(pub SharedApp);

impl Module for Game {
    fn name(&self) -> &'static str {
        "game"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "game.info",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("game_info"))
            },
            risk: |_| Risk::Low,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "install", needs: Some("game.info") }, Op { name: "installs", needs: Some("game.info") }]
    }

    fn call(&self, op: &str, _args: &Json, _caller: &Caller) -> Result<Json, HostError> {
        let installs = self.0.installs();
        Ok(if op == "install" { json!(installs.first()) } else { json!(installs) })
    }
}

pub struct Notify(pub SharedApp);

impl Module for Notify {
    fn name(&self) -> &'static str {
        "notify"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "notify.show",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("notify_show"))
            },
            risk: |_| Risk::Low,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "show", needs: Some("notify.show") }]
    }

    fn call(&self, _op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let short = |key: &str| Ok::<String, HostError>(text(args, key)?.chars().take(300).collect());
        self.0.notify(&caller.plugin, &short("title")?, &short("body")?);
        Ok(Json::Null)
    }
}

pub struct Clipboard(pub SharedApp);

impl Module for Clipboard {
    fn name(&self) -> &'static str {
        "clipboard"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "clipboard.write",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("clipboard_write"))
            },
            risk: |_| Risk::Low,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "write", needs: Some("clipboard.write") }]
    }

    fn call(&self, _op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        need_press(caller)?;
        // A picture that a module made, by its name.
        if let Some(image) = args.get("image") {
            let Some(Content::Image(image)) = image.as_str().and_then(|name| caller.kept(name)) else {
                return Err(HostError::new(ErrorKind::Missing, "there is no such picture"));
            };
            self.0.copy_image(&image)?;
        } else {
            self.0.copy(text(args, "text")?);
        }
        Ok(Json::Null)
    }
}

/// For what may only follow a press by the user.
pub(super) fn need_press(caller: &Caller) -> Result<(), HostError> {
    if caller.pressed { Ok(()) } else { Err(HostError::denied("only right after the user pressed something")) }
}

/// The plugins in the app's navigation.
#[derive(Clone, Default)]
pub struct Pins(Arc<Mutex<Vec<String>>>);

impl Pins {
    pub fn set(&self, pins: &[String]) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = pins.to_vec();
    }

    fn has(&self, plugin: &str) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|id| id == plugin)
    }
}

/// A place in the navigation. It needs no capability: the user is asked.
pub struct Shell {
    app: SharedApp,
    pins: Pins,
    /// Who was told no, until the app starts anew.
    declined: Mutex<Vec<String>>,
}

impl Shell {
    pub fn new(app: SharedApp, pins: Pins) -> Self {
        Self { app, pins, declined: Mutex::default() }
    }
}

impl Module for Shell {
    fn name(&self) -> &'static str {
        "shell"
    }

    fn capabilities(&self) -> Vec<Capability> {
        Vec::new()
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "isPinned", needs: None }, Op { name: "askToPin", needs: None }]
    }

    fn call(&self, op: &str, _args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let pinned = self.pins.has(&caller.plugin);
        if op == "isPinned" || pinned {
            return Ok(pinned.into());
        }
        need_press(caller)?;
        let declined = || self.declined.lock().unwrap_or_else(PoisonError::into_inner);
        if declined().contains(&caller.plugin) {
            return Ok(false.into());
        }
        let yes = self.app.ask_pin(&caller.plugin);
        if !yes {
            declined().push(caller.plugin.clone());
        }
        Ok(yes.into())
    }
}

pub struct Links(pub SharedApp);

impl Module for Links {
    fn name(&self) -> &'static str {
        "links"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "links.open",
            describe: |params| {
                only_keys(params, &["hosts"])?;
                if anywhere(params) {
                    return Ok(Text::new("links_open_all"));
                }
                let hosts = check_hosts(params)?;
                Ok(Text::new("links_open").with("hosts", hosts.join(", ")))
            },
            risk: |params| if anywhere(params) { Risk::Medium } else { Risk::Low },
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "open", needs: Some("links.open") }]
    }

    fn call(&self, _op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        need_press(caller)?;
        let url = url::Url::parse(text(args, "url")?).map_err(|error| HostError::invalid(error.to_string()))?;
        let plain = url.scheme() == "https" && url.username().is_empty() && url.password().is_none();
        if !(plain && caller.grants.iter().any(anywhere)) {
            host_allowed(&url, &caller.grants)?;
        }
        self.0.open_url(url.as_str());
        Ok(Json::Null)
    }
}

/// `"hosts": ["*"]`, for links from a list that its server changes.
fn anywhere(params: &Json) -> bool {
    strings(params, "hosts").is_ok_and(|hosts| hosts == ["*"])
}

pub struct ElevateModule(pub Arc<dyn Elevate>);

impl Module for ElevateModule {
    fn name(&self) -> &'static str {
        "elevate"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability { name: "elevate.run", describe: |_| Ok(Text::default()), risk: |_| Risk::High }]
    }

    fn describe(&self, _capability: &Capability, params: &Json) -> Result<Text, String> {
        only_keys(params, &["operations"])?;
        let known = self.0.operations();
        let mut texts = Vec::new();
        for name in strings(params, "operations")? {
            let (_, text) =
                known.iter().find(|(known, _)| *known == name).ok_or_else(|| format!("unknown operation {name:?}"))?;
            texts.push(text.clone());
        }
        let text = Text::new("elevate_run");
        Ok(text.with("operations", texts))
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "run", needs: Some("elevate.run") }]
    }

    fn call(&self, _op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        need_press(caller)?;
        let operation = text(args, "operation")?;
        let allowed = |grant: &Json| strings(grant, "operations").is_ok_and(|list| list.contains(&operation));
        if !caller.grants.iter().any(allowed) {
            return Err(HostError::denied(format!("the manifest doesn't declare the operation {operation}")));
        }
        let answer = caller.ask_rights(|| Some(self.0.run(operation, &args["args"])));
        answer.unwrap_or_else(|| Err(HostError::new(ErrorKind::Cancelled, "the user said no for this press")))
    }
}
