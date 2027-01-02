//! One running script: a plugin's page, its server or one run of a worker, in a
//! sandbox on a thread of its own.
//!
//! The script only ever computes within a *turn*: everything that happened
//! since the last one goes in, the new page comes out. What it asks of the app
//! runs on other threads and comes back as part of a later turn, so a turn is
//! pure computing and has a short limit. A script that breaks a limit is
//! stopped for good; the window never waits for any of it.

use crate::canvas::{Metrics, Picture};
use crate::drawing::Drawing;
use crate::kept::{Content, Kept};
use crate::locale;
use crate::manifest::Right;
use crate::module::{Caller, ErrorKind, HostError, InputEvent, Prompts};
use crate::modules::Modules;
use crate::package::Package;
use crate::subscriptions::{MakeCaller, Subscriptions};
use crate::tree::{Node, Tree};
use crate::wasm;
use psychoscript::{
    Clock, Data, DiagnosticKind, HostFunction, HostValue, Limits, ProgramOptions, Runtime, Session as Vm, thread_clock,
};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BinaryHeap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const RUNTIME: &str = concat!(
    include_str!("ui.js"),
    include_str!("runtime.js"),
    include_str!("web.js"),
    include_str!("canvas.js"),
    include_str!("globals.js"),
);

/// How long a script goes on that nobody looks at: a worker's run, and a page
/// after the user left it. In front of the user a page has all the time it wants.
const UNSEEN: Duration = Duration::from_secs(30 * 60);
/// How long one turn of an overlay or a server may compute: they are always
/// there, and nobody waits for them to be done.
const TURN_MS: u64 = 2_000;
/// Theirs hang when they take this long in real time, in something the limits
/// don't reach (a regular expression's backtracking).
const STUCK: Duration = Duration::from_secs(15);
/// They may compute for half the time on average, and so many seconds at once.
const SPAN: f64 = 20.0;
const HEAP: u64 = 64 << 20;
/// A page that computes this long is said to.
const LONG: u64 = 1_000;
/// Who sleeps for less is at work.
const NAP: Duration = Duration::from_millis(100);
const MAX_SOURCE: usize = 4 << 20;
const MAX_PAGE_BYTES: usize = 4 << 20;
/// Calls to the app at once, and waiting.
const MAX_RUNNING: usize = 8;
const MAX_WAITING: usize = 500;
/// Of what waits, together.
const MAX_WAITING_BYTES: usize = 64 << 20;
/// Calls and naps the script hasn't heard of again. One with more never will: its
/// answers fill the app's memory, which no limit of the script counts.
const MAX_OPEN: usize = 20_000;
/// What the plugin's other scripts posted and this one hasn't read.
const MAX_POSTED: usize = 1_000;
/// How long a press counts for what needs one.
const PRESSED: Duration = Duration::from_secs(5);
/// Events reach the script this often at most.
const FRAME: Duration = Duration::from_millis(16);
const LOG_LINES: usize = 200;
/// What happened on the page, waiting for the script.
const MAX_HAPPENED: usize = 1_000;

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Starting,
    Running,
    /// The worker's run ended well.
    Finished,
    Stopped(Stop),
}

/// Why a script doesn't run any more.
#[derive(Clone, Debug, PartialEq)]
pub enum Stop {
    /// By the user, or its page was closed.
    Closed,
    TooLong,
    TooMuchMemory,
    /// It doesn't come back; its thread is lost until the app ends.
    Stuck,
    Failed(String),
}

/// `plugin.post` and `plugin.run`, which are between a plugin's scripts, and what
/// only the store knows of its server.
pub type Between = Arc<dyn Fn(&str, &Json) -> Result<Json, HostError> + Send + Sync>;
pub type Wake = Arc<dyn Fn() + Send + Sync>;
/// A call of the app: its number, name and arguments.
type Call = (u64, String, Json);

/// What a script is started with.
pub struct Start {
    pub plugin: String,
    pub script: Script,
    /// What the script reads as `info()`.
    pub info: Json,
    /// From [`language`].
    pub language: Json,
    pub rights: Vec<Right>,
    pub modules: Modules,
    /// With the pictures a canvas draws.
    pub package: Arc<Package>,
    pub metrics: Arc<Metrics>,
    pub kind: Kind,
    /// Something on the page changed, or its state.
    pub wake: Wake,
    pub between: Between,
    /// Whether it may use an ability now, asked for each event.
    pub hears: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

/// A package's script, by the end of its name.
pub enum Script {
    /// The bundle, which leaves its exports in `__plugin`.
    Js(Arc<str>),
    /// See [`wasm`].
    Wasm(Arc<[u8]>),
    /// By its name in the package, which is read on the script's own thread.
    File(String),
}

/// What runs it.
enum Engine {
    Js(Box<Vm>),
    Wasm(Box<wasm::Script>),
}

pub enum Kind {
    Page,
    /// The page over the game.
    Overlay,
    /// With what started it.
    Worker(Json),
    /// The plugin's server: without a page like a worker, and there until it is
    /// closed like a page.
    Server,
}

enum Event {
    /// For the script's next turn.
    Turn(Json),
    /// Something the script listens to happened: see [`Subscriptions::take`].
    Events,
    Close,
}

pub struct Session {
    shared: Arc<Shared>,
    events: Sender<Event>,
}

pub(crate) struct Shared {
    id: u64,
    plugin: String,
    rights: Vec<Right>,
    modules: Modules,
    page: Mutex<Option<Arc<Node>>>,
    /// What the script's changes belong to, and whether an error stands in its
    /// place.
    tree: Mutex<(Tree, bool)>,
    /// What is on each canvas.
    pub pictures: Mutex<BTreeMap<String, Arc<Picture>>>,
    /// The assets a canvas is about to draw, for the page to read them.
    pub images: Mutex<Vec<String>>,
    /// What happened on the page since the script's last turn, by handler.
    happened: Mutex<Vec<(u64, Json)>>,
    /// The script waits for the next frame, and the app drew the last one.
    pub wants_frame: AtomicBool,
    drawn: AtomicBool,
    state: Mutex<State>,
    log: Mutex<VecDeque<String>>,
    stopped: Arc<AtomicBool>,
    /// See [`MAX_OPEN`] and [`MAX_POSTED`].
    open: AtomicUsize,
    posted: AtomicUsize,
    /// The same for the JavaScript engine, which wants it to stay: a byte for
    /// each script.
    halt: &'static AtomicBool,
    bounds: Bounds,
    /// An overlay or a server.
    lasting: bool,
    /// Since when nobody has looked at it, as from [`now`]; 0 while the page is
    /// in front of the user.
    left: AtomicU64,
    /// It waits, and has nothing under way.
    idle: AtomicBool,
    /// The turn that was said to take long.
    told: AtomicU64,
    focused: AtomicBool,
    /// Its page has changes of the user's that would be lost.
    unsaved: AtomicBool,
    subscriptions: Subscriptions,
    /// Keys and buttons whose press was copied to an observing module.
    held: Mutex<HashSet<String>>,
    /// Milliseconds since [`epoch`], 0 for never.
    pressed: AtomicU64,
    prompts: Arc<Prompts>,
    kept: Arc<Kept>,
    /// When the running turn began; 0 between turns.
    turn: AtomicU64,
    pub wake: Wake,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What differs in tests.
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    pub unseen: Duration,
    pub span: f64,
}

impl Default for Bounds {
    fn default() -> Self {
        Self { unseen: UNSEEN, span: SPAN }
    }
}

/// Milliseconds since the first call, never 0.
fn now() -> u64 {
    static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
    EPOCH.elapsed().as_millis() as u64 + 1
}

impl Shared {
    pub fn log(&self, line: impl Into<String>) {
        let line: String = line.into().chars().take(2_000).collect();
        self.tell(&line);
        let mut log = lock(&self.log);
        if log.len() == LOG_LINES {
            log.pop_front();
        }
        log.push_back(line);
    }

    /// For the scripts of the plugins' repository, in builds for development.
    fn tell(&self, line: &str) {
        if cfg!(debug_assertions) && std::env::var_os("SCTOOLBOX_PLUGIN_LOG").is_some() {
            eprintln!("plugin {}: {line}", self.plugin);
        }
    }

    /// Only the first reason counts.
    fn end(&self, state: State) {
        {
            let mut current = lock(&self.state);
            if matches!(*current, State::Stopped(_) | State::Finished) {
                return;
            }
            if let State::Stopped(stop) = &state
                && *stop != Stop::Closed
            {
                self.tell(&format!("stopped: {stop:?}"));
            }
            *current = state;
        }
        self.stopped.store(true, Ordering::Relaxed);
        self.halt.store(true, Ordering::Relaxed);
        self.kept.clear();
        self.subscriptions.end();
        self.modules.close(self.id);
        (self.wake)();
    }

    /// Nobody has looked at it for longer than it may go on.
    fn is_over(&self) -> bool {
        let left = self.left.load(Ordering::Relaxed);
        left != 0 && now().saturating_sub(left) > self.bounds.unseen.as_millis() as u64
    }
}

impl Session {
    pub fn start(start: Start) -> std::io::Result<Self> {
        Self::start_within(start, Bounds::default())
    }

    pub fn start_within(start: Start, bounds: Bounds) -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let (events, queue) = channel();
        let shared = Arc::new(Shared {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            plugin: start.plugin.clone(),
            rights: start.rights.clone(),
            modules: start.modules.clone(),
            page: Mutex::new(None),
            tree: Mutex::new((Tree::of(start.package.clone()), false)),
            pictures: Mutex::default(),
            images: Mutex::default(),
            happened: Mutex::default(),
            wants_frame: AtomicBool::new(false),
            drawn: AtomicBool::new(false),
            state: Mutex::new(State::Starting),
            log: Mutex::default(),
            stopped: Arc::default(),
            open: AtomicUsize::new(0),
            posted: AtomicUsize::new(0),
            halt: Box::leak(Box::default()),
            bounds,
            lasting: matches!(start.kind, Kind::Overlay | Kind::Server),
            left: AtomicU64::new(if matches!(start.kind, Kind::Worker(_)) { now() } else { 0 }),
            idle: AtomicBool::new(false),
            told: AtomicU64::new(0),
            focused: AtomicBool::new(false),
            unsaved: AtomicBool::new(false),
            subscriptions: {
                let events = events.clone();
                // A session that ended has nobody listening.
                Subscriptions::new(start.hears.clone(), move || drop(events.send(Event::Events)))
            },
            held: Mutex::default(),
            pressed: AtomicU64::new(0),
            prompts: Arc::default(),
            kept: Arc::default(),
            turn: AtomicU64::new(0),
            wake: start.wake.clone(),
        });
        let (own, sender) = (shared.clone(), events.clone());
        std::thread::Builder::new().name(format!("plugin-{}", start.plugin)).spawn(move || {
            let run = std::panic::AssertUnwindSafe(|| run(start, &own, &queue, &sender));
            let end = match std::panic::catch_unwind(run) {
                Ok(state) => state,
                Err(_) => State::Stopped(Stop::Failed("the script engine failed".into())),
            };
            own.turn.store(0, Ordering::Relaxed);
            own.end(end);
        })?;
        Ok(Self { shared, events })
    }

    /// The latest page; `None` before the first.
    pub fn page(&self) -> Option<Arc<Node>> {
        lock(&self.shared.page).clone()
    }

    pub fn state(&self) -> State {
        let computes = self.computes();
        if computes > 0 && self.shared.is_over() {
            self.shared.end(State::Stopped(Stop::TooLong));
        } else if self.shared.lasting && computes > STUCK.as_millis() as u64 {
            self.shared.end(State::Stopped(Stop::Stuck));
        }
        lock(&self.shared.state).clone()
    }

    /// For how long its running turn has, in milliseconds; 0 between turns.
    fn computes(&self) -> u64 {
        let began = self.shared.turn.load(Ordering::Relaxed);
        if began == 0 { 0 } else { now().saturating_sub(began).max(1) }
    }

    /// Whether its page doesn't answer because it computes.
    pub fn is_computing(&self) -> bool {
        self.computes() > LONG
    }

    /// Every other second or so: ends what has to end, and has the page drawn
    /// again when it begins to take long.
    pub(crate) fn look(&self) {
        self.state();
        let turn = self.shared.turn.load(Ordering::Relaxed);
        if self.is_computing() && self.shared.told.swap(turn, Ordering::Relaxed) != turn {
            (self.shared.wake)();
        }
    }

    /// The user has the page before them, or left it. Then it goes on for half
    /// an hour. After that it rests until they are back; only what it computes
    /// at that moment can't wait, and ends it.
    pub fn front(&self, front: bool) {
        let left = &self.shared.left;
        if !front {
            // The first time counts.
            let _ = left.compare_exchange(0, now(), Ordering::Relaxed, Ordering::Relaxed);
        } else if left.swap(0, Ordering::Relaxed) != 0 {
            let _ = self.events.send(Event::Events);
        }
    }

    /// Whether it still has something to do, and may: it computes, or waits for
    /// what it asked of the app.
    pub fn is_busy(&self) -> bool {
        let runs = matches!(self.state(), State::Starting | State::Running);
        runs && !self.shared.idle.load(Ordering::Relaxed) && !self.shared.is_over()
    }

    /// The parameters it was given for an ability.
    pub(crate) fn grants(&self, capability: &str) -> Vec<Json> {
        let rights = self.shared.rights.iter().filter(|right| right.name == capability);
        rights.map(|right| right.params.clone()).collect()
    }

    /// Whether it was given an ability at all.
    pub fn allowed(&self, capability: &str) -> bool {
        self.shared.rights.iter().any(|right| right.name == capability)
    }

    /// Whether the user loses changes when it ends now.
    pub fn unsaved(&self) -> bool {
        self.shared.unsaved.load(Ordering::Relaxed) && !matches!(self.state(), State::Stopped(_))
    }

    /// As in [`Caller::session`].
    pub(crate) fn id(&self) -> u64 {
        self.shared.id
    }

    pub(crate) fn plugin(&self) -> &str {
        &self.shared.plugin
    }

    /// What a module kept for this page under a name like `native:7`.
    pub fn kept(&self, name: &str) -> Option<Content> {
        self.shared.kept.get(name)
    }

    /// The file behind `<image source>`: what the script could read itself.
    /// May take its time.
    pub fn open_file(&self, source: &Json) -> Result<std::fs::File, HostError> {
        let caller = caller(&self.shared, &self.events);
        self.shared.modules.open(source, &self.shared.rights, |grants| caller(0, grants))
    }

    /// For the plugin's developer, once for each.
    pub fn warn(&self, warning: String) {
        if !lock(&self.shared.log).contains(&warning) {
            self.shared.log(warning);
        }
    }

    /// What it wrote to `console`, and its errors.
    pub fn log(&self) -> Vec<String> {
        lock(&self.shared.log).iter().cloned().collect()
    }

    fn turn(&self, event: Json) {
        // A script that ended has nobody listening.
        let _ = self.events.send(Event::Turn(event));
    }

    /// Runs a handler of the page. `pressed`: because the user pressed
    /// something, not only typed or scrolled.
    pub fn press(&self, handler: u64, args: Vec<Json>, pressed: bool) {
        if pressed {
            self.shared.pressed.store(now(), Ordering::Relaxed);
        }
        self.turn(json!({ "type": "press", "handler": handler, "args": args }));
    }

    /// The rows of a list that are in sight.
    pub fn rows(&self, key: &str, start: usize, end: usize) {
        self.turn(json!({ "type": "rows", "key": key, "start": start, "end": end }));
    }

    /// The pictures of the package that its canvases have asked for since the
    /// last call.
    pub fn take_images(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.shared.images))
    }

    /// What is on a canvas of the page.
    pub fn picture(&self, canvas: &str) -> Option<Arc<Picture>> {
        lock(&self.shared.pictures).get(canvas).cloned()
    }

    /// The app draws the page right now: a script that animates may go on. It
    /// never gets ahead of what is shown, and rests while nothing is.
    pub fn drawn(&self) {
        self.shared.drawn.store(true, Ordering::Release);
        if self.shared.wants_frame.load(Ordering::Acquire) {
            let _ = self.events.send(Event::Events);
        }
    }

    /// The room the page has.
    pub fn resize(&self, width: f32, height: f32) {
        self.turn(json!({ "type": "size", "width": width.round(), "height": height.round() }));
    }

    /// Something happened to one of the page's elements: `type`, as the event is
    /// called, and its values, for this handler. Movements are put together
    /// until the script's next turn.
    pub fn happened(&self, handler: u64, mut event: Json) {
        if matches!(event["type"].as_str(), Some("pointerdown" | "keydown")) {
            self.shared.pressed.store(now(), Ordering::Relaxed);
        }
        {
            let mut waiting = lock(&self.shared.happened);
            let full = waiting.len() >= MAX_HAPPENED;
            let same = |(last, before): &&mut (u64, Json)| *last == handler && before["type"] == event["type"];
            match (waiting.last_mut().filter(same), event["type"].as_str()) {
                (Some(last), Some("pointermove" | "layout" | "scroll" | "time")) => last.1 = event,
                (Some(last), Some("wheel")) => {
                    for name in ["deltaX", "deltaY"] {
                        let sum = event[name].as_f64().unwrap_or_default() + last.1[name].as_f64().unwrap_or_default();
                        event[name] = sum.into();
                    }
                    last.1 = event;
                }
                _ if full => return,
                _ => waiting.push((handler, event)),
            }
        }
        let _ = self.events.send(Event::Events);
    }

    /// What another of the plugin's scripts posted: a worker's id, or what the
    /// script is.
    pub fn message(&self, message: &Json, from: &str) {
        if self.shared.posted.fetch_add(1, Ordering::Relaxed) >= MAX_POSTED {
            self.shared.posted.fetch_sub(1, Ordering::Relaxed);
            return self.warn(format!("more than {MAX_POSTED} messages wait: newer ones are lost"));
        }
        self.turn(json!({ "type": "message", "message": message, "from": from }));
    }

    /// The app's language changed: see [`language`].
    pub fn language(&self, package: &Package, locale: &str) {
        self.turn(json!({ "type": "locale", "language": language(package, locale) }));
    }

    pub fn focus(&self, focused: bool) {
        if self.shared.focused.swap(focused, Ordering::Relaxed) == focused {
            return;
        }
        self.shared.subscriptions.focus(focused);
        if !focused {
            lock(&self.shared.held).clear();
            self.shared.modules.iter().for_each(|module| module.blur(self.shared.id));
        }
    }

    /// Whether the plugin is told what the user presses right now: for the
    /// sign on its page.
    pub fn listening(&self) -> bool {
        self.wants_input() || self.shared.subscriptions.listening()
    }

    /// Whether keys and buttons should go to [`Self::input`] as well as to the
    /// page.
    pub fn observes_input(&self) -> bool {
        self.shared.modules.iter().any(|module| module.observes_input(self.shared.id))
    }

    /// Whether keys should go to [`Self::input`] instead of to the page.
    pub fn wants_input(&self) -> bool {
        self.shared.modules.iter().any(|module| module.wants_input(self.shared.id))
    }

    /// A key or button, for the modules that want it or a copy. `typing`: a text
    /// field has the keyboard. What is typed is not copied; the release of a
    /// key pressed before is.
    pub fn input(&self, event: &InputEvent, typing: bool) {
        let id = self.shared.id;
        let copied = match event.pressed() {
            Some((name, true)) if !typing => {
                lock(&self.shared.held).insert(name);
                true
            }
            Some((name, false)) => lock(&self.shared.held).remove(&name),
            Some(_) => false,
            None => !typing,
        };
        for module in self.shared.modules.iter() {
            if module.wants_input(id) || (copied && module.observes_input(id)) {
                module.input(id, event);
            }
        }
    }

    pub fn close(&self) {
        // Stuck or not: nothing of it counts from here on.
        self.state();
        self.shared.end(State::Stopped(Stop::Closed));
        let _ = self.events.send(Event::Close);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

/// What `t` and `locale` go by.
pub fn language(package: &Package, locale: &str) -> Json {
    json!({
        "locale": locale::tag(locale),
        "direction": locale::direction(locale),
        "messages": package.messages(locale),
    })
}

fn limits(shared: &Shared) -> Limits {
    let turn = shared.lasting.then_some(TURN_MS);
    Limits {
        stop: Some(shared.halt),
        clock: Clock::ThreadCpu,
        timeout_ms: turn,
        slice_ms: turn,
        max_heap_bytes: Some(HEAP),
        max_source_bytes: Some(MAX_SOURCE),
        max_result_bytes: Some(MAX_PAGE_BYTES),
        max_output_bytes: Some(64 << 10),
        max_objects: Some(1_000_000),
        max_strings: Some(1_000_000),
        ..Limits::default()
    }
}

type Run = dyn Fn(u64, &str, &Json) + Send + Sync;

/// The script's calls to the app, each on a thread while there are few.
struct Calls {
    /// With the number of threads at work.
    waiting: Mutex<(VecDeque<(Call, usize)>, usize)>,
    /// Until the answer is on its way to the script.
    unanswered: Arc<AtomicUsize>,
    modules: Modules,
    run: Box<Run>,
}

impl Calls {
    fn add(self: &Arc<Self>, id: u64, op: String, args: Json) -> bool {
        // Runs start in the order they were asked for, and the last word on
        // unsaved changes counts.
        if self.modules.is_quick(&op) || matches!(&*op, "plugin.run" | "plugin.unsaved") {
            self.unanswered.fetch_add(1, Ordering::Relaxed);
            (self.run)(id, &op, &args);
            return true;
        }
        let bytes = weight(&args);
        let mut waiting = lock(&self.waiting);
        let all = waiting.0.iter().map(|(_, bytes)| bytes).sum::<usize>();
        if waiting.0.len() >= MAX_WAITING || all + bytes > MAX_WAITING_BYTES {
            return false;
        }
        waiting.0.push_back(((id, op, args), bytes));
        self.unanswered.fetch_add(1, Ordering::Relaxed);
        if waiting.1 < MAX_RUNNING {
            waiting.1 += 1;
            let calls = self.clone();
            std::thread::spawn(move || {
                loop {
                    let next = {
                        let mut waiting = lock(&calls.waiting);
                        let next = waiting.0.pop_front();
                        if next.is_none() {
                            waiting.1 -= 1;
                        }
                        next
                    };
                    let Some(((id, op, args), _)) = next else { return };
                    (calls.run)(id, &op, &args);
                }
            });
        }
        true
    }
}

/// About what it takes of the memory.
fn weight(json: &Json) -> usize {
    size_of::<Json>()
        + match json {
            Json::String(text) => text.len(),
            Json::Array(items) => items.iter().map(weight).sum(),
            Json::Object(items) => items.iter().map(|(key, item)| key.len() + weight(item)).sum(),
            _ => 0,
        }
}

fn answer(id: u64, result: Result<Json, HostError>) -> Event {
    Event::Turn(match result {
        Ok(value) => json!({ "type": "done", "id": id, "ok": true, "value": value }),
        Err(error) => {
            let kind = format!("{:?}", error.kind).to_lowercase();
            json!({ "type": "done", "id": id, "ok": false, "value": error.message, "kind": kind })
        }
    })
}

/// Who asks, for the app's modules.
fn caller(shared: &Arc<Shared>, events: &Sender<Event>) -> MakeCaller {
    let (shared, events) = (shared.clone(), events.clone());
    Arc::new(move |call, grants| {
        let (events, pressed) = (events.clone(), shared.pressed.load(Ordering::Relaxed));
        Caller {
            plugin: shared.plugin.clone(),
            grants,
            session: shared.id,
            focused: shared.focused.load(Ordering::Relaxed),
            pressed: pressed != 0 && now().saturating_sub(pressed) <= PRESSED.as_millis() as u64,
            press: pressed,
            prompts: shared.prompts.clone(),
            kept: shared.kept.clone(),
            progress: Arc::new(move |data| {
                let _ = events.send(Event::Turn(json!({ "type": "progress", "id": call, "data": data })));
            }),
            stopped: shared.stopped.clone(),
        }
    })
}

fn calls(start: &Start, shared: &Arc<Shared>, events: &Sender<Event>) -> Arc<Calls> {
    let (rights, modules, package) = (start.rights.clone(), start.modules.clone(), start.package.clone());
    let (between, hears) = (start.between.clone(), start.hears.clone());
    let (shared, events) = (shared.clone(), events.clone());
    let (is_page, is_server) = (matches!(start.kind, Kind::Page | Kind::Overlay), matches!(start.kind, Kind::Server));
    let all = modules.clone();
    let unanswered = Arc::<AtomicUsize>::default();
    let open = unanswered.clone();
    let caller = caller(&shared, &events);
    let run = move |id: u64, op: &str, args: &Json| {
        if shared.stopped.load(Ordering::Relaxed) {
            return;
        }
        let work = || match op {
            "events.on" => {
                let focused = shared.focused.load(Ordering::Relaxed);
                let added = shared.subscriptions.add(args, &modules, &rights, &caller, is_page, focused);
                // The session may have ended, or its focus changed, meanwhile.
                if shared.stopped.load(Ordering::Relaxed) {
                    shared.subscriptions.end();
                } else if focused != shared.focused.load(Ordering::Relaxed) {
                    shared.subscriptions.focus(!focused);
                }
                added
            }
            "events.off" => {
                shared.subscriptions.remove(args["id"].as_u64().unwrap_or_default());
                Ok(Json::Null)
            }
            "content.release" => {
                shared.kept.release(args["name"].as_str().unwrap_or_default());
                Ok(Json::Null)
            }
            "assets.size" => asset_size(&package, args).map(|(_, size)| size.into()),
            "assets.read" => read_asset(&package, args),
            TRIGGER if !hears(ACT) => Err(HostError::denied("the user doesn't let phones trigger actions")),
            TRIGGER if is_server => between("server.tap", args).and_then(|tap| {
                let press = tap.as_u64().unwrap_or_default();
                let pressed = |grants| Caller { pressed: true, press, ..caller(id, grants) };
                modules.call(op, args, &rights, pressed)
            }),
            "plugin.unsaved" if is_page => {
                shared.unsaved.store(args["unsaved"].as_bool().unwrap_or_default(), Ordering::Relaxed);
                Ok(Json::Null)
            }
            _ if op.starts_with("plugin.") => between(op, args),
            _ => modules.call(op, args, &rights, |grants| caller(id, grants)),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err(HostError::failed(format!("{op} failed inside the app"))));
        // Before the script hears of it, and so goes on. The session may be gone.
        open.fetch_sub(1, Ordering::Relaxed);
        let _ = events.send(answer(id, result));
    };
    Arc::new(Calls { waiting: Mutex::default(), unanswered, modules: all, run: Box::new(run) })
}

fn asset_size<'a>(package: &Package, args: &'a Json) -> Result<(&'a str, u64), HostError> {
    let name = crate::modules::text(args, "asset")?;
    let missing = || HostError::new(ErrorKind::Missing, format!("there is no {name:?} in the package's assets"));
    Ok((name, package.asset_size(name).ok_or_else(missing)?))
}

/// `{asset, offset, length, text}` gives `{data, end}`: up to a megabyte, as
/// text or in Base64, and where the next part begins. The scripts' own side puts
/// the parts together. A text is never cut within a character.
fn read_asset(package: &Package, args: &Json) -> Result<Json, HostError> {
    use base64::Engine as _;
    const PART: u64 = 1 << 20;
    let (name, size) = asset_size(package, args)?;
    let number = |name: &str, usual| args[name].as_u64().unwrap_or(usual);
    let (offset, length) = (number("offset", 0).min(size), number("length", PART).min(PART));
    let mut part = package.part(&format!("assets/{name}"), offset, length).map_err(HostError::failed)?;
    let data = if args["text"] == true {
        // The rest of what may be a character, when more is to come.
        let cut = match std::str::from_utf8(&part) {
            Err(error) if error.error_len().is_none() && offset + (part.len() as u64) < size => error.valid_up_to(),
            _ => part.len(),
        };
        part.truncate(cut);
        let text = std::str::from_utf8(&part);
        let text = text.map_err(|_| HostError::failed(format!("{name} is not text in UTF-8")))?;
        text.trim_start_matches('\u{feff}').to_string()
    } else {
        base64::prelude::BASE64_STANDARD.encode(&part)
    };
    Ok(json!({ "data": data, "end": offset + part.len() as u64 }))
}

/// What the player has to start each time. In a server's script a message of a
/// phone stands for the press.
const TRIGGER: &str = "telemetry.trigger";
pub(crate) const ACT: &str = "telemetry.act";

/// What no module has: the session and the store do these themselves.
pub(crate) const OPS: &[&str] = &[
    "app.sleep",
    "assets.read",
    "assets.size",
    "content.release",
    "events.off",
    "events.on",
    "plugin.post",
    "plugin.run",
    "plugin.unsaved",
];

/// A call of `app.sleep`, the soonest first in a heap.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Sleep(std::cmp::Reverse<Instant>, u64);

/// What the script's host functions leave for the loop.
#[derive(Default)]
struct Inbox {
    finished: Option<String>,
    sleeps: Vec<(u64, u64)>,
}

enum Program {
    Js(Arc<str>),
    Wasm(wasm::Module),
}

fn program(script: Script, package: &Package) -> Result<Program, String> {
    match script {
        Script::File(name) => program(package.script(&name)?, package),
        Script::Js(text) => Ok(Program::Js(text)),
        Script::Wasm(bytes) => wasm::compile(&bytes).map(Program::Wasm),
    }
}

fn run(mut start: Start, shared: &Arc<Shared>, queue: &Receiver<Event>, events: &Sender<Event>) -> State {
    let began = Instant::now();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let calls = calls(&start, shared, events);
    // A worker's run has an end.
    let ends = matches!(start.kind, Kind::Worker(_));
    if ends {
        give_way();
    }
    let ask = ask(shared, events, &inbox, &calls);
    // A large module takes seconds to read and compile. That is the app's work
    // and not the script's: no limit counts it, and nothing of it stays here.
    let program = match program(std::mem::replace(&mut start.script, Script::Js("".into())), &start.package) {
        Ok(program) => program,
        Err(problem) => return State::Stopped(Stop::Failed(problem)),
    };
    if shared.stopped.load(Ordering::Relaxed) {
        return State::Stopped(Stop::Closed);
    }
    shared.turn.store(now(), Ordering::Relaxed);
    let started = match program {
        Program::Js(script) => begin_js(&script, globals(&start, shared, &inbox, ask), shared),
        Program::Wasm(module) => begin_wasm(&module, &start, shared, &inbox, ask),
    };
    shared.turn.store(0, Ordering::Relaxed);
    let mut engine = match started {
        Ok(engine) => engine,
        Err(stop) => return State::Stopped(stop),
    };
    *lock(&shared.state) = State::Running;

    let mut sleeps = BinaryHeap::<Sleep>::new();
    // Events wait to be fetched; when they were fetched last.
    let (mut waiting, mut fed) = (false, began);
    let mut budget = shared.lasting.then(|| Budget::new(shared.bounds.span));
    let mut batch = vec![match start.kind {
        Kind::Page | Kind::Overlay => json!({ "type": "start" }),
        Kind::Worker(trigger) => json!({ "type": "work", "trigger": trigger }),
        Kind::Server => json!({ "type": "work", "trigger": { "type": "start" } }),
    }];
    loop {
        if let Err(stop) = turn(&mut engine, std::mem::take(&mut batch), shared, budget.as_mut()) {
            return State::Stopped(stop);
        }
        // The next frame comes after this one was drawn.
        if shared.wants_frame.load(Ordering::Acquire) && !shared.drawn.load(Ordering::Acquire) {
            (shared.wake)();
        }
        let left = std::mem::take(&mut *lock(&inbox));
        // A server's script set up what it listens to, and stays.
        if let Some(error) = left.finished.filter(|error| ends || !error.is_empty()) {
            return if error.is_empty() { State::Finished } else { State::Stopped(Stop::Failed(error)) };
        }
        sleeps.extend(
            left.sleeps
                .into_iter()
                .map(|(id, ms)| Sleep(std::cmp::Reverse(Instant::now() + Duration::from_millis(ms)), id)),
        );
        // A page left long ago keeps what comes for later.
        let rests = || !ends && shared.is_over();
        while batch.is_empty() || rests() {
            let rests = rests();
            let events = (waiting && !rests).then(|| fed + FRAME);
            let deadline = ends.then(|| began + shared.bounds.unseen);
            let naps = sleeps.peek().is_some_and(|sleep| sleep.0.0 < Instant::now() + NAP);
            shared
                .idle
                .store(rests || !(naps || waiting || calls.unanswered.load(Ordering::Relaxed) > 0), Ordering::Relaxed);
            let next = sleeps.peek().map(|sleep| sleep.0.0).into_iter().chain(deadline).chain(events).min();
            let wait = next.map_or(Duration::from_secs(3600), |next| next.saturating_duration_since(Instant::now()));
            match queue.recv_timeout(wait) {
                Ok(Event::Turn(event)) => batch.push(event),
                Ok(Event::Events) => waiting = true,
                Ok(Event::Close) | Err(RecvTimeoutError::Disconnected) => return State::Stopped(Stop::Closed),
                Err(RecvTimeoutError::Timeout) => {}
            }
            while let Ok(event) = queue.try_recv() {
                match event {
                    Event::Turn(event) => batch.push(event),
                    Event::Events => waiting = true,
                    Event::Close => return State::Stopped(Stop::Closed),
                }
            }
            shared.idle.store(false, Ordering::Relaxed);
            let time = Instant::now();
            if deadline.is_some_and(|deadline| time >= deadline) {
                return State::Stopped(Stop::TooLong);
            }
            if waiting && !rests && time >= fed + FRAME {
                (waiting, fed) = (false, time);
                let happened = std::mem::take(&mut *lock(&shared.happened));
                if !happened.is_empty() {
                    let events =
                        happened.into_iter().map(|(handler, event)| json!({ "handler": handler, "event": event }));
                    batch.push(json!({ "type": "input", "events": events.collect::<Vec<_>>() }));
                }
                let lists = shared.subscriptions.take();
                if !lists.is_empty() {
                    batch.push(json!({ "type": "events", "lists": lists }));
                }
                if shared.drawn.load(Ordering::Acquire) && shared.wants_frame.swap(false, Ordering::AcqRel) {
                    shared.drawn.store(false, Ordering::Release);
                    batch.push(json!({ "type": "frame", "time": began.elapsed().as_secs_f64() * 1000.0 }));
                }
            }
            while sleeps.peek().is_some_and(|sleep| sleep.0.0 <= time) {
                let Some(Sleep(_, id)) = sleeps.pop() else { break };
                batch.push(json!({ "type": "done", "id": id, "ok": true, "value": null }));
            }
        }
    }
}

/// What nobody waits for doesn't take the processor from the game.
fn give_way() {
    // The thread that calls is meant by both.
    #[cfg(target_os = "linux")]
    // SAFETY: takes only numbers.
    let done = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) } == 0;
    #[cfg(windows)]
    let done = {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: the handle stands for this thread and needs no closing.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) != 0 }
    };
    #[cfg(not(any(target_os = "linux", windows)))]
    let done = true;
    if !done {
        tracing::debug!("a worker's thread keeps its priority");
    }
}

/// Computing time, in seconds: what is left. Half of the time that goes by
/// comes back.
struct Budget {
    left: f64,
    most: f64,
    at: Instant,
}

impl Budget {
    fn new(most: f64) -> Self {
        Self { left: most, most, at: Instant::now() }
    }

    fn spend(&mut self, seconds: f64) -> bool {
        self.left = (self.left + self.at.elapsed().as_secs_f64() * 0.5).min(self.most) - seconds;
        self.at = Instant::now();
        self.left > 0.0
    }
}

fn turn(engine: &mut Engine, batch: Vec<Json>, shared: &Shared, budget: Option<&mut Budget>) -> Result<(), Stop> {
    let began = now();
    shared.turn.store(began, Ordering::Relaxed);
    let cpu = thread_clock::ThreadClock::current_now().unwrap_or_default();
    for (kind, open) in [("done", &shared.open), ("message", &shared.posted)] {
        open.fetch_sub(batch.iter().filter(|event| event["type"] == kind).count(), Ordering::Relaxed);
    }
    let batch = Json::Array(batch).to_string();
    let outcome = match engine {
        Engine::Js(vm) => Ok(vm.call("turn", &[Data::from(Json::from(batch))])),
        Engine::Wasm(script) => Err(script.turn(&batch)),
    };
    let spent = thread_clock::ThreadClock::current_now().unwrap_or_default().saturating_sub(cpu);
    shared.turn.store(0, Ordering::Relaxed);
    if shared.open.load(Ordering::Relaxed) > MAX_OPEN {
        return Err(Stop::TooMuchMemory);
    }
    if shared.stopped.load(Ordering::Relaxed) {
        return Err(Stop::Closed);
    }
    if now() - began > LONG {
        // It was said to compute.
        (shared.wake)();
    }
    if let Ok(outcome) = &outcome {
        outcome.log_lines().into_iter().for_each(|line| shared.log(line));
    }
    if budget.is_some_and(|budget| !budget.spend(spent.as_secs_f64())) {
        return Err(Stop::TooLong);
    }
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(page) => return page.map(|page| show(&page, shared)),
    };
    match outcome.json() {
        Ok(page) => show(page.as_str().unwrap_or_default(), shared),
        // An error in view() doesn't end the script: the next turn may be
        // well again.
        Err(error) if error.kind == DiagnosticKind::ExecutionFailure => {
            shared.log(error.message.to_string_lossy());
            show_error(&error.message.to_string_lossy(), shared);
        }
        Err(error) => return Err(stop(&error)),
    }
    Ok(())
}

fn show(changes: &str, shared: &Shared) {
    let (made, warnings) = {
        let (tree, failed) = &mut *lock(&shared.tree);
        if changes.is_empty() && !*failed {
            return;
        }
        let made = tree.change(if changes.is_empty() { "[]" } else { changes });
        *failed = made.is_err();
        (made, tree.warnings())
    };
    for warning in warnings {
        // One mistake in a list is one mistake.
        if !lock(&shared.log).contains(&warning) {
            shared.log(warning);
        }
    }
    match made {
        Ok(page) => {
            *lock(&shared.page) = Some(page);
            (shared.wake)();
        }
        Err(error) => show_error(&error, shared),
    }
}

/// In place of a page that can't be drawn.
fn show_error(error: &str, shared: &Shared) {
    lock(&shared.tree).1 = true;
    let props = json!({ "title": "view()", "text": error, "tone": "bad" });
    let props = Arc::new(props.as_object().cloned().unwrap_or_default());
    *lock(&shared.page) = Some(Arc::new(Node { kind: "callout".into(), props, ..Node::default() }));
    (shared.wake)();
}

fn stop(error: &psychoscript::Diagnostic) -> Stop {
    use DiagnosticKind as Kind;
    match error.kind {
        Kind::TimeoutExceeded | Kind::SliceExceeded => Stop::TooLong,
        Kind::MemoryLimitExceeded | Kind::ObjectLimitExceeded | Kind::StringLimitExceeded => Stop::TooMuchMemory,
        _ => Stop::Failed(error.message.to_string_lossy().into_owned()),
    }
}

/// How a script asks for something; the answer is an event of a later turn.
fn ask(
    shared: &Arc<Shared>,
    events: &Sender<Event>,
    inbox: &Arc<Mutex<Inbox>>,
    calls: &Arc<Calls>,
) -> impl Fn(u64, String, Json) + Send + Sync + use<> {
    let (shared, calls, events, inbox) = (shared.clone(), calls.clone(), events.clone(), inbox.clone());
    move |id, op, args| {
        if shared.open.fetch_add(1, Ordering::Relaxed) >= MAX_OPEN {
            // Seen by what computes right now, and after its turn.
            shared.stopped.store(true, Ordering::Relaxed);
            return shared.halt.store(true, Ordering::Relaxed);
        }
        if op == "app.sleep" {
            let ms = args["ms"].as_f64().unwrap_or_default().clamp(1.0, 86_400_000.0);
            lock(&inbox).sleeps.push((id, ms as u64));
        } else if !calls.add(id, op, args) {
            let error = HostError::new(ErrorKind::Limit, "too many calls at once");
            let _ = events.send(answer(id, Err(error)));
        }
    }
}

fn begin_js(script: &str, globals: Vec<(&'static str, HostValue)>, shared: &Shared) -> Result<Engine, Stop> {
    let runtime = Runtime::make().globals(move |_| globals.clone()).limits(limits(shared)).offload(false);
    let program = format!("{RUNTIME}\n{script}\nreturn __rt.entry(__plugin);");
    let (vm, started) = runtime.session(program.as_str(), &ProgramOptions::new());
    started.log_lines().into_iter().for_each(|line| shared.log(line));
    started.result.map(|_| Engine::Js(Box::new(vm))).map_err(|error| stop(&error))
}

fn begin_wasm(
    module: &wasm::Module,
    start: &Start,
    shared: &Arc<Shared>,
    inbox: &Arc<Mutex<Inbox>>,
    ask: impl Fn(u64, String, Json) + Send + 'static,
) -> Result<Engine, Stop> {
    let (log, inbox) = (shared.clone(), inbox.clone());
    let host = wasm::Host {
        call: Box::new(ask),
        log: Box::new(move |line| log.log(line)),
        finished: Box::new(move |error| lock(&inbox).finished = Some(error)),
        drawing: drawing(start, shared),
        stopped: shared.stopped.clone(),
        turn: shared.lasting.then_some(Duration::from_millis(TURN_MS)),
        memory: HEAP as usize,
    };
    let about = json!({ "info": start.info, "language": start.language });
    wasm::Script::start(module, host, &about).map(|script| Engine::Wasm(Box::new(script)))
}

fn globals(
    start: &Start,
    shared: &Arc<Shared>,
    inbox: &Arc<Mutex<Inbox>>,
    ask: impl Fn(u64, String, Json) + Send + Sync + 'static,
) -> Vec<(&'static str, HostValue)> {
    let text = |args: &[HostValue], i: usize| args.get(i).and_then(HostValue::as_str).unwrap_or_default().to_string();
    let call = HostFunction::new(move |args, _| {
        let id = args.first().and_then(HostValue::as_f64).unwrap_or_default() as u64;
        ask(id, text(&args, 1), serde_json::from_str(&text(&args, 2)).unwrap_or_default());
        HostValue::Undefined
    });
    let error = {
        let shared = shared.clone();
        HostFunction::new(move |args, _| {
            shared.log(text(&args, 0));
            HostValue::Undefined
        })
    };
    let finished = {
        let inbox = inbox.clone();
        HostFunction::new(move |args, _| {
            lock(&inbox).finished = Some(text(&args, 0));
            HostValue::Undefined
        })
    };
    let plural = HostFunction::new(move |args, _| {
        let number = args.get(1).and_then(HostValue::as_f64).unwrap_or_default();
        HostValue::from(locale::plural(&text(&args, 0), number))
    });
    let format = HostFunction::new(move |args, _| {
        let options: Json = serde_json::from_str(&text(&args, 3)).unwrap_or_default();
        let number = args.get(2).and_then(HostValue::as_f64).unwrap_or(f64::NAN);
        HostValue::from(locale::format(&text(&args, 0), &text(&args, 1), number, &options))
    });
    let began = Instant::now();
    let mut globals = canvas_globals(start, shared);
    globals.extend(vec![
        ("__now", HostFunction::new(move |_, _| HostValue::Number(began.elapsed().as_secs_f64() * 1000.0)).into()),
        ("__format", format.into()),
        ("__language", HostValue::from(start.language.to_string())),
        ("__plural", plural.into()),
        ("__info", HostValue::from(start.info.to_string())),
        ("__call", call.into()),
        ("__error", error.into()),
        ("__finished", finished.into()),
        ("__settle", HostFunction::new_async(|_, _| std::future::ready(Ok(HostValue::Undefined))).into()),
    ]);
    globals
}

fn bytes(value: Option<&HostValue>) -> Vec<u8> {
    match value {
        Some(HostValue::Bytes(bytes)) => bytes.clone(),
        Some(HostValue::TypedArray(array)) => array.to_vec(),
        _ => Vec::new(),
    }
}

/// What `canvas.js` calls. Each answers with what was wrong, or nothing.
fn canvas_globals(start: &Start, shared: &Arc<Shared>) -> Vec<(&'static str, HostValue)> {
    fn text(args: &[HostValue], i: usize) -> &str {
        args.get(i).and_then(HostValue::as_str).unwrap_or_default()
    }
    fn number(args: &[HostValue], i: usize) -> f64 {
        args.get(i).and_then(HostValue::as_f64).unwrap_or_default()
    }
    fn is(args: &[HostValue], i: usize) -> bool {
        matches!(args.get(i), Some(HostValue::Bool(true)))
    }
    fn numbers(numbers: &[f64]) -> HostValue {
        HostValue::Array(numbers.iter().map(|number| Some(HostValue::Number(*number))).collect())
    }
    fn outcome(result: Result<(), String>) -> HostValue {
        result.map_or_else(HostValue::from, |()| HostValue::Undefined)
    }
    let drawing = Arc::new(drawing(start, shared));
    let global = |name, run: fn(&Drawing, &[HostValue]) -> HostValue| {
        let drawing = drawing.clone();
        (name, HostFunction::new(move |args, _| run(&drawing, &args)).into())
    };
    vec![
        global("__image", |drawing, args| {
            drawing.image_gone(number(args, 0) as u32);
            HostValue::Undefined
        }),
        global("__asset", |drawing, args| match drawing.image(number(args, 0) as u32, text(args, 1)) {
            Ok((width, height)) => numbers(&[width.into(), height.into()]),
            Err(error) => HostValue::from(error),
        }),
        global("__bitmap", |drawing, args| {
            outcome(drawing.bitmap(number(args, 0) as u32, number(args, 1) as u32, number(args, 2) as u32))
        }),
        global("__write", |drawing, args| outcome(drawing.write(number(args, 0) as u32, &bytes(args.get(1))))),
        global("__path", |drawing, args| {
            outcome(drawing.path(text(args, 0), number(args, 1) as u32, &bytes(args.get(2)), is(args, 3)))
        }),
        global("__picture", |drawing, args| {
            if args.len() < 2 {
                drawing.picture_gone(text(args, 0));
                return HostValue::Undefined;
            }
            outcome(drawing.picture(text(args, 0), &bytes(args.get(1)), text(args, 2)))
        }),
        global("__measure", |drawing, args| {
            let made = drawing.measure(text(args, 0), number(args, 1) as f32, is(args, 2), number(args, 3));
            numbers(&made.map(f64::from))
        }),
        global("__font", |drawing, args| HostValue::Number(drawing.font(text(args, 0)))),
        global("__animate", |drawing, _| {
            drawing.animate();
            HostValue::Undefined
        }),
    ]
}

fn drawing(start: &Start, shared: &Arc<Shared>) -> Drawing {
    Drawing {
        package: start.package.clone(),
        shared: shared.clone(),
        metrics: start.metrics.clone(),
        shelf: Mutex::default(),
    }
}
