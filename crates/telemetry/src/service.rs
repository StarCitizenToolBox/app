//! The one connection to the game, there while it is turned on and somebody
//! listens.

use crate::{frame, secret};
use sc_telemetry_client::stream::AUTH_RETRY_GAP;
use sc_telemetry_client::{
    BACKOFF_MIN, ClientError, ContractLatch, Link, Passphrase, connect, list_triggerable_actions, retry_delay,
    service_client, trigger_game_action,
};
use sc_telemetry_proto::v1::{TelemetryStreamRequest, TriggerableAction};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Handle};
use tokio::sync::oneshot;

const PORT: u16 = 2942;
/// So long after the first listener the game is asked for often: it may be
/// starting.
const SOON: Duration = Duration::from_secs(120);

/// `telemetry.json` beside the program's settings.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Settings {
    enabled: bool,
    actions: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    passphrase: Option<String>,
    /// For a game whose `grpc.client.server.port` is another.
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Connection {
    /// Turned off, or nobody listens.
    #[default]
    Off,
    /// The game isn't running, or its telemetry is off.
    Waiting,
    Connected,
    /// The game has another passphrase.
    Unauthorized,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Status {
    pub enabled: bool,
    /// The user lets plugins trigger actions in the game.
    pub actions: bool,
    pub connection: Connection,
}

pub(crate) type Heard = Box<dyn Fn(&Arc<Map<String, Json>>) + Send + Sync>;
type Told = Box<dyn Fn(Status) + Send + Sync>;

#[derive(Default)]
struct State {
    settings: Settings,
    connection: Connection,
    last: u64,
    listeners: BTreeMap<u64, Arc<Heard>>,
    watchers: BTreeMap<u64, Arc<Told>>,
    running: Option<Running>,
}

struct Running {
    /// Dropped, the connection ends.
    _end: oneshot::Sender<()>,
    number: u64,
    runtime: Handle,
    /// While it is connected.
    link: Option<Link>,
}

struct Inner {
    file: PathBuf,
    again: Duration,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct Service(Arc<Inner>);

/// Ends what it stands for when it is dropped.
pub struct Guard {
    service: Service,
    number: u64,
}

impl Drop for Guard {
    fn drop(&mut self) {
        {
            let mut state = self.service.state();
            state.listeners.remove(&self.number);
            state.watchers.remove(&self.number);
        }
        self.service.settle(false);
    }
}

/// Whether the game could have it.
pub fn is_passphrase(text: &str) -> bool {
    matches!(Passphrase::parse(text), Ok(Some(_)))
}

impl Service {
    /// With the settings in `file`, which needn't exist.
    pub fn open(file: PathBuf) -> Self {
        Self::open_with(file, Duration::from_secs(20))
    }

    /// `again`: until a passphrase the game refused is tried once more.
    pub fn open_with(file: PathBuf, again: Duration) -> Self {
        let settings = std::fs::read(&file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let state = State { settings: settings.unwrap_or_default(), ..State::default() };
        Self(Arc::new(Inner { file, again, state: Mutex::new(state) }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn status(&self) -> Status {
        let state = self.state();
        let Settings { enabled, actions, .. } = state.settings;
        Status { enabled, actions, connection: state.connection }
    }

    /// With the passphrase the game has; see [`is_passphrase`].
    pub fn turn_on(&self, passphrase: &str) -> std::io::Result<()> {
        if !is_passphrase(passphrase) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        self.change(|settings| {
            settings.enabled = true;
            settings.passphrase = secret::seal(passphrase.trim());
        })
    }

    /// For all plugins, and forgets the passphrase.
    pub fn turn_off(&self) -> std::io::Result<()> {
        self.change(|settings| (settings.enabled, settings.actions, settings.passphrase) = (false, false, None))
    }

    /// Whether plugins may trigger actions, while it is on.
    pub fn allow_actions(&self, allowed: bool) -> std::io::Result<()> {
        let written = {
            let mut state = self.state();
            state.settings.actions = allowed && state.settings.enabled;
            self.write(&state.settings)
        };
        self.tell();
        written
    }

    fn change(&self, change: impl FnOnce(&mut Settings)) -> std::io::Result<()> {
        let written = {
            let mut state = self.state();
            change(&mut state.settings);
            self.write(&state.settings)
        };
        self.settle(true);
        written
    }

    fn write(&self, settings: &Settings) -> std::io::Result<()> {
        if let Some(folder) = self.0.file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&self.0.file)?;
        serde_json::to_writer_pretty(file, settings).map_err(Into::into)
    }

    /// Every frame, until the guard goes.
    pub(crate) fn listen(&self, heard: Heard) -> Guard {
        let number = {
            let mut state = self.state();
            state.last += 1;
            let number = state.last;
            state.listeners.insert(number, Arc::new(heard));
            number
        };
        self.settle(false);
        Guard { service: self.clone(), number }
    }

    /// The status now and whenever it changes, until the guard goes.
    pub fn watch(&self, told: impl Fn(Status) + Send + Sync + 'static) -> Guard {
        let mut state = self.state();
        state.last += 1;
        let number = state.last;
        let told: Arc<Box<dyn Fn(Status) + Send + Sync>> = Arc::new(Box::new(told));
        state.watchers.insert(number, told.clone());
        drop(state);
        // After that, or a change in between would be missed.
        self.until_told(|status| told(status));
        Guard { service: self.clone(), number }
    }

    /// Connects or ends the connection, as is wanted now. `anew`: also when
    /// there is one, for another passphrase.
    fn settle(&self, anew: bool) {
        {
            let mut state = self.state();
            let wanted = state.settings.enabled && !state.listeners.is_empty();
            if state.running.is_some() && (anew || !wanted) {
                state.running = None;
            }
            if wanted && state.running.is_none() {
                match self.start(&mut state) {
                    Ok(running) => state.running = Some(running),
                    Err(error) => tracing::warn!(%error, "telemetry"),
                }
            }
            state.connection = match state.running {
                Some(_) if state.connection == Connection::Off || anew => Connection::Waiting,
                Some(_) => state.connection,
                None => Connection::Off,
            };
        }
        self.tell();
    }

    fn start(&self, state: &mut State) -> std::io::Result<Running> {
        state.last += 1;
        let (number, service) = (state.last, self.clone());
        let passphrase = state.settings.passphrase.as_deref().and_then(secret::open);
        let passphrase = passphrase.and_then(|text| Passphrase::parse(&text).ok().flatten());
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let (end, ended) = oneshot::channel::<()>();
        let running = Running { _end: end, number, runtime: runtime.handle().clone(), link: None };
        let addr = format!("127.0.0.1:{}", state.settings.port.unwrap_or(PORT));
        let after_rejection = state.connection == Connection::Unauthorized;
        std::thread::Builder::new().name("telemetry".into()).spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = ended => {}
                    () = service.follow(number, &addr, passphrase, after_rejection) => {}
                }
            });
        })?;
        Ok(running)
    }

    /// Connects, and again whenever the connection ends. The SDK's own loop
    /// only keeps the newest frame; what happened in the others counts too.
    async fn follow(&self, number: u64, addr: &str, passphrase: Option<Passphrase>, after_rejection: bool) {
        if after_rejection {
            tokio::time::sleep(AUTH_RETRY_GAP).await;
        }
        let soon = Some(tokio::time::Instant::now() + SOON);
        let mut attempt = 0;
        loop {
            let begun = Instant::now();
            let ended = self.stream(number, addr, passphrase.as_ref()).await;
            if matches!(ended, Err(ClientError::Unauthenticated)) {
                // A game that was started before its `user.cfg` was changed has the
                // old one until it is started again. Seldom: many wrong ones make it
                // slow to answer.
                self.now(number, Connection::Unauthorized, None);
                tokio::time::sleep(self.0.again).await;
                continue;
            }
            if let Err(error) = ended {
                tracing::debug!(%error, "telemetry");
            }
            let was_there = self.now(number, Connection::Waiting, None) == Some(Connection::Connected);
            if was_there && begun.elapsed() >= BACKOFF_MIN {
                attempt = 0;
            }
            tokio::time::sleep(retry_delay(attempt, tokio::time::Instant::now(), soon)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    async fn stream(&self, number: u64, addr: &str, passphrase: Option<&Passphrase>) -> Result<(), ClientError> {
        let link = connect(addr, passphrase).await?;
        let mut frames = service_client(&link).telemetry_stream(TelemetryStreamRequest {}).await?.into_inner();
        // The passphrase was right: a wrong one doesn't get here.
        self.now(number, Connection::Connected, Some(link));
        let mut contract = ContractLatch::default();
        while let Some(frame) = frames.message().await? {
            contract.absorb(&frame);
            let details = contract.current().and_then(|contract| contract.details.as_ref());
            let read = Arc::new(frame::read(&frame, details));
            let listeners: Vec<_> = self.state().listeners.values().cloned().collect();
            listeners.iter().for_each(|heard| heard(&read));
        }
        Ok(())
    }

    /// The connection's state from now on; what it was before. `None` when
    /// another one has taken over.
    fn now(&self, number: u64, connection: Connection, link: Option<Link>) -> Option<Connection> {
        let before = {
            let mut state = self.state();
            state.running.as_mut().filter(|running| running.number == number)?.link = link;
            std::mem::replace(&mut state.connection, connection)
        };
        if before != connection {
            self.tell();
        }
        Some(before)
    }

    fn tell(&self) {
        self.until_told(|status| {
            let watchers: Vec<_> = self.state().watchers.values().cloned().collect();
            watchers.iter().for_each(|told| told(status));
        });
    }

    /// Another thread may tell of a change while this one still tells of what was
    /// before. Who comes last looks again, so the last that is told is what is.
    fn until_told(&self, tell: impl Fn(Status)) {
        let mut told = None;
        loop {
            let status = self.status();
            if told == Some(status) {
                return;
            }
            tell(status);
            told = Some(status);
        }
    }

    fn link(&self) -> Option<(Handle, Link)> {
        let state = self.state();
        let running = state.running.as_ref()?;
        let link = running.link.clone()?;
        Some((running.runtime.clone(), link))
    }

    /// What the game lets a tool press; `None` without a connection. Blocks.
    pub(crate) fn actions(&self) -> Option<Result<Vec<TriggerableAction>, String>> {
        let (runtime, link) = self.link()?;
        let actions = wait(&runtime, async move { list_triggerable_actions(&link).await })?;
        Some(actions.map_err(|error| error.to_string()))
    }

    /// Triggers an action of the game, for the player who just pressed ours. Blocks.
    pub(crate) fn trigger(&self, action: String, hold_ms: Option<u32>) -> Option<Result<String, String>> {
        let (runtime, link) = self.link()?;
        let status = wait(&runtime, async move { trigger_game_action(&link, &action, hold_ms).await })?;
        let name = |status: sc_telemetry_proto::v1::TriggerGameActionStatus| {
            frame::short("TriggerGameActionStatus", status.as_str_name()).to_string()
        };
        Some(status.map(name).map_err(|error| error.to_string()))
    }
}

/// Runs it where the connection lives. `None` when that ends first.
fn wait<T: Send + 'static>(runtime: &Handle, work: impl Future<Output = T> + Send + 'static) -> Option<T> {
    let (done, answer) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        // Nobody waits any more when the page closed.
        let _ = done.send(work.await);
    });
    answer.recv_timeout(Duration::from_secs(10)).ok()
}

/// Lets a value through every so often.
pub(crate) struct Pace {
    every: Duration,
    last: Mutex<Option<Instant>>,
}

impl Pace {
    pub fn new(every: Duration) -> Self {
        Self { every, last: Mutex::new(None) }
    }

    pub fn due(&self) -> bool {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        // The game's frames aren't exactly as far apart as they should be.
        let due = last.is_none_or(|last| last.elapsed() + Duration::from_millis(5) >= self.every);
        if due {
            *last = Some(Instant::now());
        }
        due
    }
}
