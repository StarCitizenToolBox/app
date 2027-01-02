//! The sockets of paired devices: what comes in goes to the script, what the
//! script sends waits here for each of them.

use super::{ALL_WAITING, Change, Hub, Permit, SOCKETS, SOCKETS_EACH, Totals, lock, plain};
use crate::module::{ErrorKind, HostError};
use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::http::{Request, Response, StatusCode};
use axum::response::IntoResponse;
use serde_json::{Value as Json, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

pub(super) const MOST_IN: usize = 16 << 10;
const MOST_OUT: usize = 256 << 10;
/// What may wait for one client.
const WAITING: usize = 64;
const WAITING_BYTES: usize = 1 << 20;
/// For so long after a message of the phone was sent it is the player's press:
/// nothing old happens when a script, the network or the phone comes back.
const TAP: Duration = Duration::from_secs(2);
/// Messages in a second; a long one counts for more.
const RATE: f64 = 30.0;
const COUNTS: usize = 2 << 10;

/// Why a socket is closed, as its page sees it. Of the app's own range.
/// The page should load again: its device has to be paired anew, or the app
/// speaks another language.
pub(super) const RELOAD: u16 = 4001;
pub(super) const TOO_MUCH: u16 = 4002;
const TOO_SLOW: u16 = 4003;
pub(super) const SILENT: u16 = 4004;
const NO_JSON: u16 = 4005;
pub(super) const GONE: u16 = 1000;

/// A page that is connected, by a socket or by a [`super::stream`].
pub(super) struct Client {
    pub id: u64,
    pub device: String,
    queue: Mutex<Queue>,
    pub more: Notify,
    pub gone: Notify,
    pub why: AtomicU16,
    heard: Mutex<Heard>,
}

/// What it said: when, and how much more it may say now.
struct Heard {
    last: Instant,
    left: f64,
    counted: Instant,
    /// Each message it may still trigger one action in the game for.
    taps: VecDeque<Instant>,
}

#[derive(Default)]
struct Queue {
    /// With what each is the latest of.
    waiting: VecDeque<(Option<String>, Utf8Bytes)>,
    bytes: usize,
    closed: bool,
}

impl Client {
    pub fn hear(&self) {
        lock(&self.heard).last = Instant::now();
    }

    pub fn is_silent(&self, most: Duration) -> bool {
        lock(&self.heard).last.elapsed() > most
    }

    /// Whether it may say something of this length.
    fn may_say(&self, length: usize) -> bool {
        let mut heard = lock(&self.heard);
        let more = heard.counted.elapsed().as_secs_f64() * RATE;
        heard.left = (heard.left + more).min(RATE) - (1 + length / COUNTS) as f64;
        heard.counted = Instant::now();
        heard.left >= 0.0
    }

    fn said(&self, sent: Instant) {
        let taps = &mut lock(&self.heard).taps;
        taps.retain(|at| at.elapsed() <= TAP);
        taps.push_back(sent);
    }

    /// Uses up one of its messages. `false`: there is none of just now.
    fn tap(&self) -> bool {
        let taps = &mut lock(&self.heard).taps;
        taps.retain(|at| at.elapsed() <= TAP);
        taps.pop_front().is_some()
    }

    pub fn close(&self, why: u16) {
        // The first reason counts.
        let _ = self.why.compare_exchange(0, why, Ordering::AcqRel, Ordering::Acquire);
        self.gone.notify_one();
    }

    /// Nothing waits for it any more, or will.
    pub fn forget(&self, totals: &Totals) {
        let mut queue = lock(&self.queue);
        totals.waiting.fetch_sub(queue.bytes, Ordering::AcqRel);
        *queue = Queue { closed: true, ..Queue::default() };
    }

    fn add(&self, text: &Utf8Bytes, latest: Option<&str>, totals: &Totals) {
        {
            let mut queue = lock(&self.queue);
            if queue.closed {
                return;
            }
            let same = latest.and_then(|key| queue.waiting.iter().position(|(own, _)| own.as_deref() == Some(key)));
            if let Some((_, old)) = same.and_then(|at| queue.waiting.remove(at)) {
                queue.bytes -= old.len();
                totals.waiting.fetch_sub(old.len(), Ordering::AcqRel);
            }
            let all = totals.waiting.load(Ordering::Acquire) + text.len();
            if queue.waiting.len() >= WAITING || queue.bytes + text.len() > WAITING_BYTES || all > ALL_WAITING {
                drop(queue);
                return self.close(TOO_SLOW);
            }
            queue.waiting.push_back((latest.map(Into::into), text.clone()));
            queue.bytes += text.len();
            totals.waiting.fetch_add(text.len(), Ordering::AcqRel);
        }
        self.more.notify_one();
    }

    pub fn next(&self, totals: &Totals) -> Option<Utf8Bytes> {
        let mut queue = lock(&self.queue);
        let (_, text) = queue.waiting.pop_front()?;
        queue.bytes -= text.len();
        totals.waiting.fetch_sub(text.len(), Ordering::AcqRel);
        Some(text)
    }
}

/// Whether it got there, or at least as far as the system's own queue.
async fn say(socket: &mut WebSocket, message: Message, most: Duration) -> bool {
    matches!(tokio::time::timeout(most, socket.send(message)).await, Ok(Ok(())))
}

impl Hub {
    pub(super) async fn socket(
        self: &Arc<Self>,
        request: Request<Body>,
        device: String,
        permit: Arc<Permit>,
    ) -> Response<Body> {
        let (mut parts, _) = request.into_parts();
        let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(upgrade) => upgrade,
            Err(refused) => return refused.into_response(),
        };
        if !self.has_room(&device) {
            return plain(StatusCode::TOO_MANY_REQUESTS);
        }
        let hub = self.clone();
        upgrade.max_message_size(MOST_IN).max_frame_size(MOST_IN).on_upgrade(move |socket| async move {
            hub.talk(socket, device).await;
            drop(permit);
        })
    }

    pub(super) fn has_room(&self, device: &str) -> bool {
        let clients = lock(&self.clients);
        clients.len() < SOCKETS && clients.values().filter(|client| client.device == device).count() < SOCKETS_EACH
    }

    async fn talk(self: Arc<Self>, mut socket: WebSocket, device: String) {
        let why = match self.join(device) {
            Some(client) => {
                let why = tokio::select! {
                    why = self.exchange(&client, &mut socket) => why,
                    () = client.gone.notified() => client.why.load(Ordering::Acquire),
                };
                self.leave(&client);
                why
            }
            None => RELOAD,
        };
        let close = Message::Close(Some(CloseFrame { code: why, reason: Utf8Bytes::default() }));
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(close)).await;
    }

    /// `None`: its device was revoked just now, or others were quicker.
    pub(super) fn join(&self, device: String) -> Option<Arc<Client>> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let client = {
            // Held until it is in the list, which is what a revocation goes by.
            let devices = lock(&self.devices);
            if !devices.iter().any(|own| own.id == device) || !self.has_room(&device) {
                return None;
            }
            let client = Arc::new(Client {
                id: NEXT.fetch_add(1, Ordering::Relaxed),
                device,
                queue: Mutex::default(),
                more: Notify::new(),
                gone: Notify::new(),
                why: AtomicU16::new(0),
                heard: Mutex::new(Heard {
                    last: Instant::now(),
                    left: RATE,
                    counted: Instant::now(),
                    taps: VecDeque::new(),
                }),
            });
            let mut clients = lock(&self.clients);
            clients.insert(client.id, client.clone());
            self.tell(json!({ "type": "join", "client": client.id }));
            client
        };
        (self.opening.told)(Change::Clients);
        Some(client)
    }

    pub(super) fn leave(&self, client: &Client) {
        lock(&self.clients).remove(&client.id);
        client.forget(&self.opening.totals);
        self.tell(json!({ "type": "leave", "client": client.id }));
        (self.opening.told)(Change::Clients);
    }

    fn tell(&self, event: Json) {
        if let Some(sink) = &*lock(&self.sink) {
            sink.send(event);
        }
    }

    /// Ends with why it ended.
    async fn exchange(&self, client: &Client, socket: &mut WebSocket) -> u16 {
        let (times, totals) = (self.opening.times, &self.opening.totals);
        let mut ready = self.ready.subscribe();
        let mut ping = tokio::time::interval(times.ping);
        loop {
            let reads = *ready.borrow_and_update();
            tokio::select! {
                _ = ready.changed() => {}
                () = client.more.notified() => while let Some(text) = client.next(totals) {
                    if !say(socket, Message::Text(text), times.silent).await {
                        return GONE;
                    }
                },
                _ = ping.tick() => {
                    if client.is_silent(times.silent) {
                        return SILENT;
                    }
                    // A page can't see a ping: the text is for it.
                    for message in [Message::Ping(Default::default()), Message::Text(format!("~{}", self.pulse()).into())] {
                        if !say(socket, message, times.silent).await {
                            return GONE;
                        }
                    }
                }
                message = socket.recv(), if reads => {
                    client.hear();
                    let taken = match message {
                        Some(Ok(Message::Text(text))) => self.take(client, &text),
                        // A flood of them is one as well.
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => client.may_say(0).then_some(()).ok_or(TOO_MUCH),
                        Some(Ok(Message::Binary(_))) => return NO_JSON,
                        Some(Ok(Message::Close(_))) | None => return GONE,
                        // Too long, or not as it should be.
                        Some(Err(_)) => return TOO_MUCH,
                    };
                    if let Err(why) = taken {
                        return why;
                    }
                }
            }
        }
    }

    /// What the page hears now and then: the time here, which it puts before what
    /// it says, and which page this is now. One of another version or language
    /// loads itself again.
    pub(super) fn pulse(&self) -> String {
        let time = self.began.elapsed().as_millis();
        format!("{time} {} {}", self.opening.package.manifest.version, (self.opening.texts)().language)
    }

    /// When the page sent this, by its own word, and the rest. Without a time
    /// nobody knows, and it is no press.
    fn sent<'a>(&self, text: &'a str) -> (Option<Instant>, &'a str) {
        let Some((time, rest)) = text.split_once(' ') else { return (None, text) };
        let Ok(time) = time.parse().map(Duration::from_millis) else { return (None, text) };
        (self.began.checked_add(time).map(|sent| sent.min(Instant::now())), rest)
    }

    /// What a client said goes to the script, unless it is a reason to close it.
    pub(super) fn take(&self, client: &Client, text: &str) -> Result<(), u16> {
        if text.len() > MOST_IN || !client.may_say(text.len()) {
            return Err(TOO_MUCH);
        }
        let (sent, text) = self.sent(text);
        let data = serde_json::from_str::<Json>(text).map_err(|_| NO_JSON)?;
        if let Some(sent) = sent {
            client.said(sent);
        }
        self.tell(json!({ "type": "message", "client": client.id, "data": data }));
        Ok(())
    }

    /// See [`Client::tap`]. A client that is gone presses nothing any more.
    pub(super) fn tap(&self, client: u64) -> bool {
        lock(&self.clients).get(&client).is_some_and(|client| client.tap())
    }

    pub(super) fn send(&self, client: Option<u64>, text: String, latest: Option<&str>) -> Result<(), HostError> {
        if text.len() > MOST_OUT {
            return Err(HostError::new(ErrorKind::Limit, "a message has at most 256 KB"));
        }
        let text = Utf8Bytes::from(text);
        let clients = lock(&self.clients);
        for own in clients.values().filter(|own| client.is_none_or(|client| client == own.id)) {
            own.add(&text, latest, &self.opening.totals);
        }
        Ok(())
    }

    /// Of one device, or all.
    pub(super) fn close_all(&self, device: Option<&str>, why: u16) {
        let clients = lock(&self.clients);
        for client in clients.values().filter(|client| device.is_none_or(|device| device == client.device)) {
            client.close(why);
        }
    }
}
