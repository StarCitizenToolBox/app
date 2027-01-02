//! One plugin's server in the local network: a web page for paired phones and
//! tablets, and a socket between it and the plugin's server script.
//!
//! All of that is over TLS, with the app's own [`certificate`]. Who comes to the
//! same port without it gets one page that says what the browser will warn about
//! and leads on; nothing of the plugin, no code and no token goes that way.
//!
//! Everything that faces the network is here and native: who may connect, what
//! a request may look like, pairing, the files, the sockets and all limits. The
//! script only gets parsed messages of paired devices. Nothing a request says
//! is logged: it could hold a code or a token.

mod certificate;
mod files;
mod landing;
mod network;
mod pairing;
mod socket;
mod stream;

pub(crate) use certificate::Certificate;
pub use landing::LandingTexts;
pub use network::{Network, networks};
pub use pairing::{PairState, Pairing};

use crate::module::{HostError, Sink};
use crate::package::Package;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use socket::Client;
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::time::MissedTickBehavior;
use tokio_rustls::TlsAcceptor;

/// Connections to one server, and to all of them together.
const CONNECTIONS: usize = 32;
const ALL_CONNECTIONS: usize = 64;
/// Of one address, so that one device can't keep out the others.
const CONNECTIONS_EACH: usize = 12;
const SOCKETS: usize = 16;
const SOCKETS_EACH: usize = 4;
/// What waits for slow devices, of all servers together.
const ALL_WAITING: usize = 8 << 20;
/// The smallest hyper takes.
const HEAD: usize = 8 << 10;
const HEADERS: usize = 64;
/// The first byte of a TLS connection; no HTTP method starts with it.
const TLS: u8 = 0x16;
pub const DEVICES: usize = 16;
/// A device nobody used for so long has to be paired again.
const UNUSED: u64 = 90 * DAY;
const DAY: u64 = 24 * 60 * 60;

/// A phone or tablet the user let in. Of its token only the hash is kept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Device {
    /// To tell it from others here; no secret.
    pub id: String,
    /// What its browser says it is, in our words: `iPhone · Safari`.
    pub name: String,
    hash: String,
    /// In seconds since 1970; the last use to the day.
    pub first: u64,
    pub last: u64,
}

impl Device {
    pub fn expired(&self) -> bool {
        clock() > self.last + UNUSED
    }
}

/// The words on the pages that a device gets before it is paired.
#[derive(Clone, Debug)]
pub struct PairingTexts {
    /// A locale: `zh-CN`.
    pub language: String,
    pub title: String,
    pub hint: String,
    pub button: String,
    pub wrong: String,
    /// No code counts right now.
    pub closed: String,
    /// Tried too soon after the last time.
    pub wait: String,
    pub offline: String,
    pub landing: LandingTexts,
}

impl Default for PairingTexts {
    fn default() -> Self {
        Self {
            language: "en".into(),
            title: "Pair this device".into(),
            hint: "Enter the six digits that SCToolBox shows.".into(),
            button: "Pair".into(),
            wrong: "That is not the code.".into(),
            closed: "Choose \"Add a device\" in SCToolBox, then try again.".into(),
            wait: "Wait a moment, then try again.".into(),
            offline: "SCToolBox can't be reached.".into(),
            landing: LandingTexts::default(),
        }
    }
}

/// Shorter ones are for tests.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    /// For the TLS handshake, for the head of a request, and for the body of the
    /// one that has any.
    pub head: Duration,
    /// For all of a request and its answer. A file has it for each of its pieces:
    /// a large one may take as long as it needs, as long as it moves.
    pub request: Duration,
    pub ping: Duration,
    /// A device that said nothing for so long is gone.
    pub silent: Duration,
    /// How long a pairing code counts.
    pub code: Duration,
    /// Between two tries of one address.
    pub retry: Duration,
    /// How long the first messages wait for a script that doesn't listen.
    pub ready: Duration,
    /// How often to look whether the address is still this computer's.
    pub look: Duration,
    /// Without it for so long, the server ends. Waking up or changing the network
    /// takes a while.
    pub gone: Duration,
}

impl Default for Times {
    fn default() -> Self {
        let seconds = Duration::from_secs;
        Self {
            head: seconds(5),
            request: seconds(60),
            ping: seconds(20),
            silent: seconds(45),
            // Long enough to read what the browser warns about.
            code: seconds(300),
            retry: seconds(1),
            ready: seconds(10),
            look: seconds(10),
            gone: seconds(300),
        }
    }
}

/// What all servers use together.
#[derive(Default)]
pub(crate) struct Totals {
    connections: AtomicUsize,
    waiting: AtomicUsize,
}

pub(crate) enum Change {
    /// One came or went.
    Clients,
    /// One was paired, or used for the first time today.
    Devices,
    /// The address isn't this computer's any more; nothing listens now.
    AddressGone,
}

/// What a server is opened with.
pub(crate) struct Opening {
    pub plugin: String,
    pub address: SocketAddr,
    pub package: Arc<Package>,
    pub certificate: Arc<Certificate>,
    pub devices: Vec<Device>,
    pub texts: Box<dyn Fn() -> PairingTexts + Send + Sync>,
    /// Called from the server's thread, which waits for it.
    pub told: Box<dyn Fn(Change) + Send + Sync>,
    pub totals: Arc<Totals>,
    pub times: Times,
    /// Also this computer itself, for tests.
    pub local: bool,
}

/// A server that listens, until it is dropped: then every connection is gone
/// and the port is free.
pub(crate) struct Server {
    hub: Arc<Hub>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Hub {
    /// `192.168.1.5:47800`, exactly as browsers write it.
    host: String,
    /// This plugin's cookie: every server on an address gets the cookies of all.
    cookie: String,
    tls: TlsAcceptor,
    opening: Opening,
    devices: Mutex<Vec<Device>>,
    clients: Mutex<BTreeMap<u64, Arc<Client>>>,
    connections: Mutex<HashMap<IpAddr, usize>>,
    code: Mutex<Option<pairing::Code>>,
    sink: Mutex<Option<Sink>>,
    /// The script listens, or had its time.
    ready: watch::Sender<bool>,
    /// What the time on messages counts from: see [`Hub::pulse`].
    began: Instant,
    off: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn clock() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn random<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    Ok(bytes)
}

impl Server {
    pub fn open(opening: Opening) -> std::io::Result<Self> {
        let listener = std::net::TcpListener::bind(opening.address)?;
        listener.set_nonblocking(true)?;
        let others = networks(opening.local).into_iter().map(|own| own.address);
        let tls = opening.certificate.serve(opening.address.ip(), others).map_err(std::io::Error::other)?;
        let hub = Arc::new(Hub {
            // An address has one form here and in a browser: brackets around
            // IPv6, its zeros put together, no zone.
            host: opening.address.to_string(),
            cookie: format!("sct-{}", opening.plugin),
            tls: TlsAcceptor::from(tls),
            devices: Mutex::new(opening.devices.clone()),
            clients: Mutex::default(),
            connections: Mutex::default(),
            code: Mutex::default(),
            sink: Mutex::default(),
            ready: watch::Sender::new(false),
            began: Instant::now(),
            off: AtomicBool::new(false),
            opening,
        });
        let (stop, stopped) = oneshot::channel();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build()?;
        let own = hub.clone();
        let name = format!("server-{}", own.opening.plugin);
        let thread = std::thread::Builder::new().name(name).spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = stopped => {}
                    result = own.clone().listen(listener) => {
                        result.unwrap_or_else(|error| tracing::warn!(%error, "a plugin's server"));
                    }
                }
            });
            own.off.store(true, Ordering::Release);
            // With every connection.
            drop(runtime);
            own.end();
        })?;
        Ok(Self { hub, stop: Some(stop), thread: Some(thread) })
    }

    /// For a person: the page there leads on to the plugin's.
    pub fn url(&self) -> String {
        format!("http://{}", self.hub.host)
    }

    pub fn clients(&self) -> usize {
        lock(&self.hub.clients).len()
    }

    pub fn devices(&self) -> Vec<Device> {
        lock(&self.hub.devices).clone()
    }

    /// A device has to be paired again; its sockets are closed now.
    pub fn revoke(&self, device: &str) {
        lock(&self.hub.devices).retain(|own| own.id != device);
        self.hub.close_all(Some(device), socket::RELOAD);
    }

    /// Every page loads again.
    pub fn renew(&self) {
        self.hub.close_all(None, socket::RELOAD);
    }

    pub fn pair(&self) -> Result<Pairing, pairing::Full> {
        Pairing::open(self.hub.clone())
    }

    /// The script hears of who is there, then of each that comes and goes, and
    /// what they say. Until the returned value is dropped.
    pub fn listen(&self, sink: Sink) -> Box<dyn std::any::Any + Send> {
        struct Listening(Arc<Hub>);
        impl Drop for Listening {
            fn drop(&mut self) {
                *lock(&self.0.sink) = None;
            }
        }
        {
            let clients = lock(&self.hub.clients);
            for id in clients.keys() {
                sink.send(json!({ "type": "join", "client": id }));
            }
            *lock(&self.hub.sink) = Some(sink);
        }
        self.hub.ready.send_replace(true);
        Box::new(Listening(self.hub.clone()))
    }

    /// Whether this client said something just now that no action was triggered
    /// for yet: one message, one action.
    pub fn tap(&self, client: u64) -> bool {
        self.hub.tap(client)
    }

    /// To one client or to all. Never waits: one that reads too slowly is closed.
    /// A client that is gone is no error, the script hears of it soon.
    pub fn send(&self, client: Option<u64>, text: String, latest: Option<&str>) -> Result<(), HostError> {
        self.hub.send(client, text, latest)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.hub.off.store(true, Ordering::Release);
        drop(self.stop.take());
        // The last owner of the store may let go of it on this very thread.
        if let Some(thread) = self.thread.take().filter(|thread| thread.thread().id() != std::thread::current().id()) {
            let _ = thread.join();
        }
    }
}

/// A connection that counts, until it is dropped.
struct Permit {
    hub: Arc<Hub>,
    from: IpAddr,
    /// It is a [`stream`], which has no end of its own.
    stays: AtomicBool,
    /// Another piece of a file was asked for since the last look.
    moved: AtomicBool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut connections = lock(&self.hub.connections);
        if let Some(count) = connections.get_mut(&self.from) {
            *count -= 1;
            if *count == 0 {
                connections.remove(&self.from);
            }
        }
        self.hub.opening.totals.connections.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Hub {
    async fn listen(self: Arc<Self>, listener: std::net::TcpListener) -> std::io::Result<()> {
        let mut listener = Some(TcpListener::from_std(listener)?);
        let times = self.opening.times;
        let mut look = tokio::time::interval(times.look);
        // A computer that slept doesn't catch up on them.
        look.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut missing: Option<Instant> = None;
        let late = tokio::time::sleep(times.ready);
        tokio::pin!(late);
        loop {
            tokio::select! {
                () = &mut late, if !*self.ready.borrow() => drop(self.ready.send_replace(true)),
                _ = look.tick() => {
                    let (own, looked) = (self.opening.address, Instant::now());
                    if networks(self.opening.local).iter().any(|network| network.address == own.ip()) {
                        // One that was there before may hear nothing any more.
                        if missing.is_some() {
                            drop(listener.take());
                            listener = TcpListener::bind(own).await.ok();
                        }
                        missing = missing.filter(|_| listener.is_none());
                    } else if looked.duration_since(*missing.get_or_insert(looked)) >= times.gone {
                        drop(listener);
                        self.off.store(true, Ordering::Release);
                        (self.opening.told)(Change::AddressGone);
                        return Ok(());
                    }
                }
                accepted = accept(listener.as_ref()) => match accepted {
                    Ok((stream, from)) => self.clone().welcome(stream, from.ip().to_canonical()),
                    // Out of handles, or the other side is gone already.
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                },
            }
        }
    }

    /// Before anything is read: whether it comes from nearby, and whether there
    /// is room.
    fn welcome(self: Arc<Self>, stream: TcpStream, from: IpAddr) {
        if !network::is_near(from, self.opening.local) {
            return;
        }
        let Some(permit) = self.admit(from).map(Arc::new) else { return };
        let most = self.opening.times.head;
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let mut first = [0];
            match tokio::time::timeout(most, stream.peek(&mut first)).await {
                Ok(Ok(1)) if first[0] == TLS => {
                    // One that doesn't trust the certificate ends here.
                    if let Ok(Ok(stream)) = tokio::time::timeout(most, self.tls.accept(stream)).await {
                        self.serve(stream, from, permit, true).await;
                    }
                }
                Ok(Ok(1)) => self.serve(stream, from, permit, false).await,
                _ => {}
            }
        });
    }

    async fn serve(
        self: Arc<Self>,
        stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
        from: IpAddr,
        permit: Arc<Permit>,
        secure: bool,
    ) {
        let times = self.opening.times;
        let held = permit.clone();
        let service = hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
            let (hub, permit) = (self.clone(), permit.clone());
            async move {
                let request = request.map(Body::new);
                Ok::<_, std::convert::Infallible>(if secure {
                    hub.answer(request, from, permit).await
                } else {
                    hub.landing(&request)
                })
            }
        });
        let connection = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(times.head)
            .max_buf_size(HEAD)
            .max_headers(HEADERS)
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades();
        tokio::pin!(connection);
        // An error is the other side's: it left, or spoke no HTTP.
        while tokio::time::timeout(times.request, &mut connection).await.is_err() {
            if !held.stays.load(Ordering::Acquire) && !held.moved.swap(false, Ordering::AcqRel) {
                break;
            }
        }
    }

    fn admit(self: &Arc<Self>, from: IpAddr) -> Option<Permit> {
        let mut connections = lock(&self.connections);
        let (own, each) = (connections.values().sum::<usize>(), connections.get(&from).copied().unwrap_or_default());
        if own >= CONNECTIONS || each >= CONNECTIONS_EACH {
            return None;
        }
        let all = &self.opening.totals.connections;
        all.try_update(Ordering::AcqRel, Ordering::Acquire, |all| (all < ALL_CONNECTIONS).then_some(all + 1)).ok()?;
        *connections.entry(from).or_default() += 1;
        drop(connections);
        Some(Permit { hub: self.clone(), from, stays: AtomicBool::new(false), moved: AtomicBool::new(false) })
    }

    /// A page of somebody else whose name leads here (DNS rebinding) has another
    /// Host; `GET http://…` goes around that header.
    fn is_meant(&self, request: &Request<Body>) -> bool {
        is_only(request.headers(), &header::HOST, &self.host) && request.uri().authority().is_none()
    }

    async fn answer(self: &Arc<Self>, request: Request<Body>, from: IpAddr, permit: Arc<Permit>) -> Response<Body> {
        let says = request.uri().path().starts_with(stream::SAY);
        let mut response = self.route(request, from, permit).await;
        // Older Safari doesn't count a socket as 'self'. An IPv6 address has no
        // place in a policy: there it needs one that does.
        let socket = if self.host.starts_with('[') { String::new() } else { format!(" wss://{}", self.host) };
        let policy = format!(
            "default-src 'self'; connect-src 'self'{socket}; img-src 'self' data:; media-src 'self' data:; \
             object-src 'none'; frame-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        );
        // Only what says something again and again keeps its connection: a new
        // one costs a handshake each time.
        let stays = says && response.status().is_success();
        dress(response.headers_mut(), &policy, stays);
        response
    }

    async fn route(self: &Arc<Self>, request: Request<Body>, from: IpAddr, permit: Arc<Permit>) -> Response<Body> {
        let headers = request.headers();
        if !self.is_meant(&request) {
            return plain(StatusCode::MISDIRECTED_REQUEST);
        }
        let path = request.uri().path().to_string();
        let says = path.strip_prefix(stream::SAY);
        let acts = says.is_some() || ["/~/socket", "/~/stream", "/~/pair"].contains(&path.as_str());
        // Browsers say where a request comes from when it matters.
        let origin = format!("https://{}", self.host);
        if (acts || headers.contains_key(header::ORIGIN)) && !is_only(headers, &header::ORIGIN, &origin) {
            return plain(StatusCode::FORBIDDEN);
        }
        let device = self.device(headers);
        let reads = matches!(*request.method(), Method::GET | Method::HEAD);
        match path.as_str() {
            "/~/pair" if request.method() == Method::POST => self.pair(request, from, device).await,
            "/~/socket" if request.method() == Method::GET => match device {
                Some(device) => self.socket(request, device, permit).await,
                None => plain(StatusCode::UNAUTHORIZED),
            },
            _ if (path == "/~/stream" || says.is_some()) && request.method() == Method::POST => match (device, says) {
                (Some(device), Some(client)) => self.say(client, request, &device).await,
                (Some(device), None) => self.stream(device, permit),
                _ => plain(StatusCode::UNAUTHORIZED),
            },
            _ if acts || !reads => plain(StatusCode::METHOD_NOT_ALLOWED),
            "/~/" => self.pairing_page(),
            "/~/pair.js" => files::whole("pair.js", include_str!("server/pair.js")),
            "/~/pair.css" => files::whole("pair.css", include_str!("server/pair.css")),
            _ => match device {
                Some(_) if path == "/~/language.json" => {
                    let locale = (self.opening.texts)().language;
                    let language = crate::session::language(&self.opening.package, &locale);
                    files::whole("language.json", language.to_string())
                }
                Some(_) => files::answer(&self.opening.package, &path, headers, permit),
                None if path == "/" => self.pairing_page(),
                None => plain(StatusCode::UNAUTHORIZED),
            },
        }
    }

    /// The paired device a request comes from.
    fn device(&self, headers: &HeaderMap) -> Option<String> {
        let cookies = headers.get_all(header::COOKIE).iter().filter_map(|value| value.to_str().ok());
        let own = cookies.flat_map(|line| line.split(';')).filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name == self.cookie).then_some(value)
        });
        // Another server on this address may have set one of this name as well.
        let hashes: Vec<String> = own.take(4).map(hash).collect();
        let today = clock();
        let (id, first_today) = {
            let mut devices = lock(&self.devices);
            let device = devices.iter_mut().find(|device| hashes.contains(&device.hash) && !device.expired())?;
            let first_today = today / DAY != device.last / DAY;
            device.last = if first_today { today } else { device.last };
            (device.id.clone(), first_today)
        };
        if first_today {
            (self.opening.told)(Change::Devices);
        }
        Some(id)
    }

    /// Nobody is there any more.
    fn end(&self) {
        let clients = std::mem::take(&mut *lock(&self.clients));
        for client in clients.values() {
            client.forget(&self.opening.totals);
        }
    }
}

/// Waits for ever without one.
async fn accept(listener: Option<&TcpListener>) -> std::io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// What every answer says to the browser. Nothing of Strict-Transport-Security:
/// it would take away the way past the warning.
fn dress(headers: &mut HeaderMap, policy: &str, stays: bool) {
    let mut set = |name: HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    };
    set(header::CONTENT_SECURITY_POLICY, policy);
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::X_FRAME_OPTIONS, "DENY");
    set(header::CACHE_CONTROL, "no-store");
    set(HeaderName::from_static("cross-origin-resource-policy"), "same-origin");
    // An upgrade has its own.
    if !stays && !headers.contains_key(header::CONNECTION) {
        headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
}

/// Whether a header is there once, with this value.
fn is_only(headers: &HeaderMap, name: &HeaderName, value: &str) -> bool {
    let mut all = headers.get_all(name).iter();
    all.next().is_some_and(|own| own.as_bytes() == value.as_bytes()) && all.next().is_none()
}

/// An answer that says nothing but this.
fn plain(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(Body::from(status.canonical_reason().unwrap_or_default()));
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Manifest;
    use std::sync::mpsc::channel;

    /// Here one that was never this computer's.
    #[test]
    fn a_lost_address_ends_it() {
        let manifest = json!({
            "id": "test", "name": { "en": "T" }, "description": { "en": "T" }, "version": "1.0.0", "api": "1.0",
            "author": "t", "icon": "puzzle", "main": "main.js",
        });
        let manifest: Manifest = serde_json::from_value(manifest).unwrap();
        let folder = tempfile::tempdir().unwrap();
        let (told, heard) = channel();
        let server = Server::open(Opening {
            plugin: "test".into(),
            address: "127.0.0.3:0".parse().unwrap(),
            package: Arc::new(Package::bare(manifest)),
            certificate: Arc::new(Certificate::new(folder.path().join("certificate.json"))),
            devices: Vec::new(),
            texts: Box::new(PairingTexts::default),
            told: Box::new(move |change| {
                let _ = told.send(matches!(change, Change::AddressGone));
            }),
            totals: Arc::default(),
            times: Times { look: Duration::from_millis(20), gone: Duration::from_millis(200), ..Times::default() },
            local: true,
        })
        .unwrap();
        assert!(heard.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(heard.recv_timeout(Duration::from_secs(10)).unwrap());
        assert!(server.hub.off.load(Ordering::Acquire));
    }
}
