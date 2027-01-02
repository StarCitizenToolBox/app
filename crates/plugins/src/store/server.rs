//! Plugins' servers for phones in the local network: which are on, what the
//! user decided about each, and what the plugin's scripts can ask and say.
//! What faces the network is [`crate::server`].
//!
//! Only the user turns one on, in the app's own dialog; it is off again when
//! the app starts anew unless they said otherwise there.

use super::shared::{Link, Listeners};
use super::{Kind, Plugins, lock};
use crate::module::{Caller, Capability, ErrorKind, EventSource, HostError, Module, Op, Risk, Sink, Text};
use crate::modules::only_keys;
use crate::package::Package;
use crate::server::{Certificate, Change, Device, Network, Opening, Pairing, Server, Times, Totals, networks};
use crate::session::{ACT, Session, State, Stop};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::any::Any;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// At once, of all plugins.
const SERVERS: usize = 4;
/// Where a first port is looked for.
const PORTS: std::ops::RangeInclusive<u16> = 47_800..=47_899;
/// What a plugin doesn't get while its server is on, unless the user said so:
/// what phones could see, and what they could do.
const READ: &str = "telemetry.read";

/// What the user decided, in `plugins.json`. It goes with the plugin.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Saved {
    pub address: Option<IpAddr>,
    pub port: Option<u16>,
    /// On from the start of the app.
    pub with_app: bool,
    /// The plugin has the game's telemetry while the server is on.
    pub telemetry: bool,
    /// Its devices may trigger the actions in the game that it declares.
    pub actions: bool,
    pub devices: Vec<Device>,
}

/// What the user chose in the dialog that turns it on.
#[derive(Clone, Copy, Debug)]
pub struct Choice {
    pub address: IpAddr,
    pub port: u16,
    pub with_app: bool,
    pub telemetry: bool,
}

/// Why a server isn't on.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerProblem {
    PortTaken(u16),
    /// This computer doesn't have the address now.
    AddressGone,
    /// As many as there can be are on.
    TooMany,
    Failed(String),
}

impl ServerProblem {
    /// For the plugin.
    fn name(&self) -> &'static str {
        match self {
            Self::PortTaken(_) => "port-taken",
            Self::AddressGone => "address-gone",
            Self::TooMany => "too-many",
            Self::Failed(_) => "failed",
        }
    }
}

/// For the list of plugins: one that has a server.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServerItem {
    /// Where it is, when it is on: `http://192.168.1.5:47800`.
    pub on: Option<String>,
    /// How many are connected.
    pub clients: usize,
    pub problem: Option<ServerProblem>,
    pub saved: Saved,
    /// It could show the game's telemetry: there is something to ask.
    pub reads_telemetry: bool,
    /// It declares actions in the game.
    pub acts: bool,
    /// How the fingerprint of the certificate begins, which all servers share,
    /// once there is one.
    pub certificate: Option<String>,
}

struct Running {
    server: Server,
    session: Session,
}

#[derive(Default)]
pub(super) struct Servers {
    running: Mutex<HashMap<String, Running>>,
    problems: Mutex<HashMap<String, ServerProblem>>,
    listeners: Listeners,
    totals: Arc<Totals>,
    certificate: OnceLock<Arc<Certificate>>,
    /// One is turned on or off at a time.
    turning: Mutex<()>,
    local: AtomicBool,
    times: Mutex<Times>,
}

impl Servers {
    /// Everything of it is gone when this returns.
    pub fn stop(&self, plugin: &str) -> bool {
        self.end(plugin, None)
    }

    /// The same, and why: who sees it off sees that as well.
    fn end(&self, plugin: &str, problem: Option<ServerProblem>) -> bool {
        let _turning = lock(&self.turning);
        let gone = {
            let mut running = lock(&self.running);
            match problem.filter(|_| running.contains_key(plugin)) {
                Some(problem) => lock(&self.problems).insert(plugin.into(), problem),
                None => lock(&self.problems).remove(plugin),
            };
            running.remove(plugin)
        };
        // Waited for without the lock, which the server's thread may want.
        gone.is_some()
    }

    /// The app's language changed: also the pages start again with it.
    pub fn language(&self, tell: impl Fn(&str, &Session)) {
        for (id, running) in lock(&self.running).iter() {
            tell(id, &running.session);
            running.server.renew();
        }
    }

    pub fn post(&self, plugin: &str, message: &Json, from: &str) -> bool {
        let running = lock(&self.running);
        running.get(plugin).map(|running| running.session.message(message, from)).is_some()
    }
}

impl Plugins {
    /// Where a server can be, the usual place first.
    pub fn networks(&self) -> Vec<Network> {
        networks(self.0.servers.local.load(Ordering::Relaxed))
    }

    /// For tests: also on this computer itself, and with other times.
    #[cfg(any(test, feature = "testing"))]
    pub fn serve_locally(&self, times: Times) {
        self.0.servers.local.store(true, Ordering::Relaxed);
        *lock(&self.0.servers.times) = times;
    }

    /// The plugin's port: the one it had, or one that is free and no other's.
    pub fn suggested_port(&self, id: &str, address: IpAddr) -> u16 {
        let others: Vec<u16> = {
            let saved = lock(&self.0.saved);
            if let Some(port) = saved.plugins.get(id).and_then(|record| record.server.port) {
                return port;
            }
            saved.plugins.values().filter_map(|record| record.server.port).collect()
        };
        let free = |port: &u16| !others.contains(port) && TcpListener::bind((address, *port)).is_ok();
        PORTS.into_iter().find(free).unwrap_or(*PORTS.start())
    }

    /// The user said yes in the app's dialog. Blocks for a moment.
    pub fn start_server(&self, id: &str, choice: Choice) -> Result<(), ServerProblem> {
        let started = self.turn_server_on(id, choice);
        if let Err(problem) = &started {
            tracing::warn!(plugin = id, ?problem, "a plugin's server didn't start");
            lock(&self.0.servers.problems).insert(id.into(), problem.clone());
        }
        self.server_told(id);
        started
    }

    fn turn_server_on(&self, id: &str, choice: Choice) -> Result<(), ServerProblem> {
        let servers = &self.0.servers;
        let _turning = lock(&servers.turning);
        let failed = |error: &dyn std::fmt::Display| ServerProblem::Failed(error.to_string());
        if lock(&servers.running).contains_key(id) {
            return Ok(());
        }
        lock(&servers.problems).remove(id);
        let (package, _) = self.ready(id).map_err(|error| failed(&error))?;
        if package.manifest.server.is_none() {
            return Err(failed(&"it has no server"));
        }
        self.change_server(id, |saved| {
            (saved.address, saved.port) = (Some(choice.address), Some(choice.port));
            (saved.with_app, saved.telemetry) = (choice.with_app, choice.telemetry);
        })
        .map_err(|error| failed(&error))?;
        if lock(&servers.running).len() >= SERVERS {
            return Err(ServerProblem::TooMany);
        }
        if choice.port < 1024 {
            return Err(failed(&"a port is between 1024 and 65535"));
        }
        if !self.networks().iter().any(|own| own.address == choice.address) {
            return Err(ServerProblem::AddressGone);
        }
        let (told, own) = (Arc::downgrade(&self.0), id.to_string());
        let app = self.0.app.clone();
        let server = Server::open(Opening {
            plugin: id.into(),
            address: SocketAddr::new(choice.address, choice.port),
            package,
            certificate: self.certificate().clone(),
            devices: self.server_saved(id).devices,
            texts: Box::new(move || app.pairing_texts()),
            told: Box::new(move |change| {
                if let Some(store) = told.upgrade().map(Plugins) {
                    store.server_changed(&own, &change);
                }
            }),
            totals: servers.totals.clone(),
            times: *lock(&servers.times),
            local: servers.local.load(Ordering::Relaxed),
        });
        let server = server.map_err(|error| match error.kind() {
            std::io::ErrorKind::AddrInUse => ServerProblem::PortTaken(choice.port),
            std::io::ErrorKind::AddrNotAvailable => ServerProblem::AddressGone,
            _ => failed(&error),
        })?;
        let (store, own) = (Arc::downgrade(&self.0), id.to_string());
        let wake = move || {
            // On the script's own thread, which the store may wait for.
            let (store, own) = (store.clone(), own.clone());
            std::thread::spawn(move || {
                store.upgrade().map(Plugins).into_iter().for_each(|store| store.script_ended(&own))
            });
        };
        // Its first call may come before it is in the list: both wait for the lock.
        let mut running = lock(&servers.running);
        let session = self.start(id, SERVER, Kind::Server, Arc::new(wake)).map_err(|error| failed(&error))?;
        running.insert(id.into(), Running { server, session });
        Ok(())
    }

    /// Those the user wants to have with the app.
    pub(super) fn start_servers(&self) {
        let saved: Vec<_> =
            lock(&self.0.saved).plugins.iter().map(|(id, record)| (id.clone(), record.server.clone())).collect();
        for (id, saved) in saved.into_iter().filter(|(_, saved)| saved.with_app) {
            let may = self.ready(&id).is_ok_and(|(package, _)| package.manifest.server.is_some());
            if let (true, Some(address), Some(port)) = (may, saved.address, saved.port) {
                // What went wrong is in the list.
                let choice = Choice { address, port, with_app: true, telemetry: saved.telemetry };
                if self.start_server(&id, choice) == Err(ServerProblem::AddressGone) {
                    self.start_later(id, choice);
                }
            }
        }
    }

    /// The app may be there before the network is, as after signing in.
    fn start_later(&self, id: String, choice: Choice) {
        let store = Arc::downgrade(&self.0);
        let Times { look, gone, .. } = *lock(&self.0.servers.times);
        std::thread::spawn(move || {
            let begun = Instant::now();
            while begun.elapsed() < gone {
                std::thread::sleep(look);
                let Some(store) = store.upgrade().map(Plugins) else { return };
                // The user may have decided something else meanwhile.
                let waits = lock(&store.0.servers.problems).get(&id) == Some(&ServerProblem::AddressGone);
                if !waits || !store.server_saved(&id).with_app {
                    return;
                }
                if store.networks().iter().any(|own| own.address == choice.address) {
                    if store.start_server(&id, choice).is_ok() {
                        store.server_told(&id);
                    }
                    return;
                }
            }
        });
    }

    pub fn stop_server(&self, id: &str) {
        if self.0.servers.stop(id) {
            self.server_told(id);
        }
    }

    fn script_ended(&self, id: &str) {
        let why = {
            let running = lock(&self.0.servers.running);
            let Some(running) = running.get(id) else { return };
            match running.session.state() {
                State::Starting | State::Running => return,
                State::Stopped(Stop::Failed(error)) => error,
                state => format!("{state:?}"),
            }
        };
        self.end_server(id, ServerProblem::Failed(why));
    }

    /// It ended by itself: off until the user turns it on again.
    fn end_server(&self, id: &str, problem: ServerProblem) {
        tracing::warn!(plugin = id, ?problem, "a plugin's server ended");
        if self.0.servers.end(id, Some(problem)) {
            self.server_told(id);
        }
    }

    fn server_changed(&self, id: &str, change: &Change) {
        match change {
            Change::Clients => self.server_told(id),
            Change::Devices => {
                let devices = || lock(&self.0.servers.running).get(id).map(|running| running.server.devices());
                let mut now = devices();
                // One that was revoked while this was written must not be back.
                while let Some(devices_now) = now {
                    if let Err(error) = self.change_server(id, |saved| saved.devices.clone_from(&devices_now)) {
                        tracing::warn!(%error, "a plugin's devices not saved");
                        break;
                    }
                    now = devices().filter(|later| *later != devices_now);
                }
                self.server_told(id);
            }
            Change::AddressGone => {
                // The server's own thread can't wait for itself.
                let (store, id) = (self.clone(), id.to_string());
                std::thread::spawn(move || store.end_server(&id, ServerProblem::AddressGone));
            }
        }
    }

    /// A code for one device; it counts while the returned value is there.
    pub fn pair(&self, id: &str) -> Result<Pairing, PairProblem> {
        let running = lock(&self.0.servers.running);
        let running = running.get(id).ok_or(PairProblem::Off)?;
        running.server.pair().map_err(|_| PairProblem::Full)
    }

    /// The device has to be paired again. What it has open is closed now.
    pub fn revoke(&self, id: &str, device: &str) -> std::io::Result<()> {
        if let Some(running) = lock(&self.0.servers.running).get(id) {
            running.server.revoke(device);
        }
        self.change_server(id, |saved| saved.devices.retain(|own| own.id != device))?;
        self.changed();
        Ok(())
    }

    /// Changes what the user decided, from now on.
    pub fn set_server(&self, id: &str, with_app: bool, telemetry: bool) -> std::io::Result<()> {
        self.change_server(id, |saved| (saved.with_app, saved.telemetry) = (with_app, telemetry))?;
        self.server_told(id);
        Ok(())
    }

    /// Whether its devices may trigger actions in the game. The app asked before.
    pub fn allow_actions(&self, id: &str, allowed: bool) -> std::io::Result<()> {
        self.change_server(id, |saved| saved.actions = allowed)?;
        self.server_told(id);
        Ok(())
    }

    /// No phone may any more, whatever the plugin: it was turned off for all.
    pub fn allow_no_actions(&self) -> std::io::Result<()> {
        self.save(|saved| saved.plugins.values_mut().for_each(|record| record.server.actions = false))?;
        let running: Vec<String> = lock(&self.0.servers.running).keys().cloned().collect();
        running.iter().for_each(|id| self.server_told(id));
        Ok(())
    }

    /// The message of a phone that the server's script triggers an action for;
    /// each counts once. What it is is a number of its own.
    pub(super) fn tap(&self, id: &str, args: &Json) -> Result<Json, HostError> {
        static LAST: AtomicU64 = AtomicU64::new(1);
        let client = args["client"].as_u64();
        let client = client.ok_or_else(|| HostError::invalid("\"client\" is the number of the phone that asks"))?;
        let running = lock(&self.0.servers.running);
        let counts = running.get(id).is_some_and(|running| running.server.tap(client));
        let denied = || HostError::denied("one action for each message of a phone, right after it");
        counts.then(|| LAST.fetch_add(1, Ordering::Relaxed).into()).ok_or_else(denied)
    }

    fn certificate(&self) -> &Arc<Certificate> {
        let file = || self.0.folder.join("certificate.json");
        self.0.servers.certificate.get_or_init(|| Arc::new(Certificate::new(file())))
    }

    /// Another certificate for all servers: each phone's browser warns again.
    pub fn renew_certificate(&self) -> std::io::Result<()> {
        let result = self.certificate().renew(self.networks().into_iter().map(|own| own.address));
        for running in lock(&self.0.servers.running).values() {
            running.server.renew();
        }
        self.changed();
        result
    }

    fn change_server(&self, id: &str, change: impl FnOnce(&mut Saved)) -> std::io::Result<()> {
        self.save(|saved| {
            if let Some(record) = saved.plugins.get_mut(id) {
                change(&mut record.server);
            }
        })
    }

    fn server_saved(&self, id: &str) -> Saved {
        let mut saved = lock(&self.0.saved).plugins.get(id).map(|record| record.server.clone()).unwrap_or_default();
        saved.devices.retain(|device| !device.expired());
        saved
    }

    /// Whether the plugin may use this ability now.
    pub(super) fn hears(&self, id: &str, capability: &str) -> bool {
        match capability {
            READ => !self.serves(id) || self.server_saved(id).telemetry,
            ACT => !self.serves(id) || self.server_saved(id).actions,
            _ => true,
        }
    }

    fn serves(&self, id: &str) -> bool {
        lock(&self.0.servers.running).contains_key(id)
    }

    /// `declares`: whether it has this ability.
    pub(super) fn server_item(&self, id: &str, declares: impl Fn(&str) -> bool) -> ServerItem {
        let (on, clients) = {
            let running = lock(&self.0.servers.running);
            running.get(id).map(|running| (running.server.url(), running.server.clients())).unzip()
        };
        let problem = lock(&self.0.servers.problems).get(id).cloned();
        let (saved, clients) = (self.server_saved(id), clients.unwrap_or_default());
        let (reads_telemetry, acts) = (declares(READ), declares(ACT));
        ServerItem { on, clients, problem, saved, reads_telemetry, acts, certificate: self.certificate().print() }
    }

    fn server_state(&self, id: &str) -> Json {
        let item = self.server_item(id, |_| false);
        json!({
            "on": item.on.is_some(), "address": item.on, "clients": item.clients,
            "telemetry": item.saved.telemetry, "actions": item.saved.actions, "problem": item.problem.as_ref().map(ServerProblem::name),
        })
    }

    fn server_told(&self, id: &str) {
        self.0.servers.listeners.tell(Some(id), |own| self.server_state(own));
        self.changed();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PairProblem {
    Off,
    /// As many devices as there can be: one has to go first.
    Full,
}

/// The name of its script among the plugin's.
pub(super) const SERVER: &str = "server";

/// `server.*`, for the scripts.
pub(super) struct ServerModule(pub Link);

const LISTEN: Option<&str> = Some("server.listen");

fn off() -> HostError {
    HostError::new(ErrorKind::Unavailable, "the server is off")
}

impl Module for ServerModule {
    fn name(&self) -> &'static str {
        SERVER
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "server.listen",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("server_listen"))
            },
            risk: |_| Risk::High,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[
            Op { name: "start", needs: LISTEN },
            Op { name: "stop", needs: LISTEN },
            Op { name: "state", needs: LISTEN },
            Op { name: "pair", needs: LISTEN },
            Op { name: "allowActions", needs: LISTEN },
            Op { name: "send", needs: LISTEN },
        ]
    }

    fn events(&self) -> &'static [EventSource] {
        &[
            EventSource { name: SERVER, needs: LISTEN, live: false },
            EventSource { name: "client", needs: LISTEN, live: false },
        ]
    }

    fn subscribe(&self, name: &str, _: &Json, caller: &Caller, sink: Sink) -> Result<Box<dyn Any + Send>, HostError> {
        let store = self.0.store()?;
        if name == SERVER {
            let state = store.server_state(&caller.plugin);
            return Ok(store.0.servers.listeners.add(&caller.plugin, sink, state));
        }
        let running = lock(&store.0.servers.running);
        let running = running.get(&caller.plugin).filter(|running| running.session.id() == caller.session);
        let running = running.ok_or_else(|| HostError::invalid("only the server's script hears clients"))?;
        Ok(running.server.listen(sink))
    }

    /// In the order the script sent them.
    fn is_quick(&self, op: &str) -> bool {
        op == "send"
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let (store, plugin) = (self.0.store()?, caller.plugin.as_str());
        let only_pressed = || {
            let denied = || HostError::denied("only right after the user pressed something");
            caller.pressed.then_some(()).ok_or_else(denied)
        };
        match op {
            "start" if !store.serves(plugin) => {
                only_pressed()?;
                // The dialog is the app's, which turns it on as the user says.
                store.0.app.ask_server(plugin);
            }
            "stop" => store.stop_server(plugin),
            "pair" => {
                only_pressed()?;
                if !store.serves(plugin) {
                    return Err(off());
                }
                store.0.app.show_pairing(plugin);
                return Ok(Json::Null);
            }
            "allowActions" if args["allowed"] == Json::Bool(true) => {
                only_pressed()?;
                // The app's dialog as well, unless it was a yes before.
                let declares = |package: &Package| package.manifest.declares(ACT);
                if !store.ready(plugin).is_ok_and(|(package, _)| declares(&package)) {
                    return Err(HostError::denied(format!("the manifest doesn't declare {ACT}")));
                }
                store.0.app.ask_phone_actions(plugin);
            }
            "allowActions" => {
                store.allow_actions(plugin, false).map_err(|error| HostError::failed(error.to_string()))?;
            }
            "send" => {
                let client = match &args["to"] {
                    Json::String(all) if all == "all" => None,
                    to => {
                        Some(to.as_u64().ok_or_else(|| HostError::invalid("\"to\" is a client's number or \"all\""))?)
                    }
                };
                let (text, latest) = (args["data"].to_string(), args["latest"].as_str());
                let running = lock(&store.0.servers.running);
                running.get(plugin).ok_or_else(off)?.server.send(client, text, latest)?;
                return Ok(Json::Null);
            }
            _ => {}
        }
        Ok(store.server_state(plugin))
    }
}
