//! Native abilities. Each comes from a [`Module`]: a name, the capabilities a
//! manifest can declare for it, and the operations plugins call.
//!
//! The host decides, before a module is asked: an operation that needs a
//! capability only reaches the module when the plugin's signed manifest
//! declares it and the user agreed to it. The module gets the declared
//! parameters and checks the arguments against them.

pub use crate::kept::Content;
use crate::kept::Kept;
use serde_json::Value as Json;
use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// A message of the app. What it says is in the app's catalogues
/// (`crates/ui/locales`, group `capability`); here it only has a name, and the
/// values that go into it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Text {
    pub id: &'static str,
    pub values: Vec<(&'static str, Value)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// The same in every language, such as a path.
    Plain(String),
    /// Messages of their own, as a list.
    Texts(Vec<Text>),
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Plain(value)
    }
}

impl From<Text> for Value {
    fn from(text: Text) -> Self {
        Self::Texts(vec![text])
    }
}

impl From<Vec<Text>> for Value {
    fn from(texts: Vec<Text>) -> Self {
        Self::Texts(texts)
    }
}

impl Text {
    pub fn new(id: &'static str) -> Self {
        Self { id, values: Vec::new() }
    }

    #[must_use]
    pub fn with(mut self, name: &'static str, value: impl Into<Value>) -> Self {
        self.values.push((name, value.into()));
        self
    }

    /// The value for the app's message; `say` turns texts within it to words,
    /// with `between` between them.
    pub fn value(&self, name: &str, between: &str, say: &dyn Fn(&Self) -> String) -> String {
        match self.values.iter().find(|(own, _)| *own == name) {
            Some((_, Value::Plain(value))) => value.clone(),
            Some((_, Value::Texts(texts))) => texts.iter().map(say).collect::<Vec<_>>().join(between),
            None => String::new(),
        }
    }
}

/// How much harm an ability can do, as the install dialog shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    /// Reads what is not personal, or only acts where the user sees it.
    Low,
    /// Reads personal data, or sends something out.
    Medium,
    /// Changes or removes what belongs to the game or the system.
    High,
}

/// What a manifest may ask of a module.
pub struct Capability {
    /// `files.read`: the module's name and what it does.
    pub name: &'static str,
    /// The parameters' meaning for the user, or what is wrong with them: a
    /// package that declares it wrongly is refused. `params` is the
    /// manifest's entry without `name` and `reason`.
    pub describe: fn(params: &Json) -> Result<Text, String>,
    pub risk: fn(params: &Json) -> Risk,
}

/// What plugins can call.
pub struct Op {
    /// Without the module's name: `readText` for `files.readText`.
    pub name: &'static str,
    /// The capability it needs. `None`: open to every plugin.
    pub needs: Option<&'static str>,
}

/// Why a call failed, as the plugin sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Denied,
    Missing,
    Cancelled,
    Unavailable,
    Invalid,
    Limit,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError {
    pub kind: ErrorKind,
    pub message: String,
}

impl HostError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    pub fn denied(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Denied, message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Invalid, message)
    }

    pub fn failed(message: impl std::fmt::Display) -> Self {
        Self::new(ErrorKind::Failed, message.to_string())
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HostError {}

/// Sends the script something on a topic it listens to with `on`.
pub type Progress = Arc<dyn Fn(Json) + Send + Sync>;

/// Who calls, and with what rights.
pub struct Caller {
    pub plugin: String,
    /// The parameters of each entry in the manifest for the capability the
    /// operation needs; at least one when it needs any.
    pub grants: Vec<Json>,
    /// One running page or worker. A module that keeps something open for it
    /// (a capture, a subscription) keeps it under this number until
    /// [`Module::close`].
    pub session: u64,
    /// The plugin's window has the keyboard.
    pub focused: bool,
    /// The user pressed something on the page in the last seconds: needed for
    /// what should never start on its own, such as listening to input.
    pub pressed: bool,
    /// Which press that was.
    pub(crate) press: u64,
    pub(crate) prompts: Arc<Prompts>,
    pub(crate) kept: Arc<Kept>,
    pub(crate) progress: Progress,
    pub(crate) stopped: Arc<AtomicBool>,
}

/// One page's questions for administrator rights.
#[derive(Default)]
pub(crate) struct Prompts {
    /// The press for which the user said no. Held while the question is open.
    declined: Mutex<u64>,
}

impl Caller {
    /// Runs `ask`, which has the system ask the user for administrator rights.
    /// Only for something the user pressed, one question at a time, and after
    /// a no not again for the same press. `None`: not asked, or `ask` itself
    /// had nothing to ask for.
    pub fn ask_rights<T>(&self, ask: impl FnOnce() -> Option<Result<T, HostError>>) -> Option<Result<T, HostError>> {
        if !self.pressed {
            return None;
        }
        let mut declined = self.prompts.declined.lock().unwrap_or_else(PoisonError::into_inner);
        if *declined == self.press {
            return None;
        }
        let answer = ask();
        if matches!(&answer, Some(Err(error)) if error.kind == ErrorKind::Cancelled) {
            *declined = self.press;
        }
        answer
    }

    /// Keeps a large text or a picture on this side. What comes back, such as
    /// `native:7`, is all the script gets; `<code source>`, `<image asset>` and
    /// `picture()` show what it stands for. It is there until the script
    /// releases it, the session ends, or newer ones need the room.
    pub fn keep(&self, content: Content) -> String {
        self.kept.keep(content)
    }

    /// What is kept under such a name.
    pub fn kept(&self, name: &str) -> Option<Content> {
        self.kept.get(name)
    }

    /// How far a call is, while it runs: what the plugin gave `call` as its
    /// third argument hears it. Also from other threads.
    pub fn progress(&self) -> Progress {
        self.progress.clone()
    }

    /// The number of the press that counts right now, if one does: what the user
    /// has to start each time goes by it.
    pub fn press(&self) -> Option<u64> {
        self.pressed.then_some(self.press)
    }

    /// Whether the page was closed or the user stopped the plugin: long work
    /// should end.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

/// Something that happens on its own.
pub struct EventSource {
    /// Unique among all modules: `input`.
    pub name: &'static str,
    /// The capability it needs. `None`: open to every plugin.
    pub needs: Option<&'static str>,
    /// Only for a page, only while it has the keyboard, and shown there: for
    /// what the user does.
    pub live: bool,
}

/// Where a subscription puts its events. The script gets them in batches, one
/// for each frame at most.
#[derive(Clone)]
pub struct Sink(pub(crate) Arc<dyn Fn(Option<String>, Json) + Send + Sync>);

impl Sink {
    /// An event that has to arrive, after those before it.
    pub fn send(&self, event: Json) {
        (self.0)(None, event);
    }

    /// A value of which only the latest counts, such as an axis of a stick:
    /// takes the place of the last one under this key.
    pub fn latest(&self, key: &str, event: Json) {
        (self.0)(Some(key.into()), event);
    }
}

pub trait Module: Send + Sync {
    /// Lowercase letters; the first part of its operations' names.
    fn name(&self) -> &'static str;

    fn capabilities(&self) -> Vec<Capability>;

    fn ops(&self) -> &'static [Op];

    /// What pages and workers can listen to with `listen`.
    fn events(&self) -> &'static [EventSource] {
        &[]
    }

    /// Starts one of [`Module::events`]; it ends when the returned value is
    /// dropped. Both may take their time: they don't run on the window's
    /// thread. `params` is what the script passed; check it against
    /// `caller.grants`.
    fn subscribe(
        &self,
        name: &str,
        params: &Json,
        caller: &Caller,
        sink: Sink,
    ) -> Result<Box<dyn Any + Send>, HostError> {
        let _ = (params, caller, sink);
        Err(HostError::invalid(format!("there are no events {name:?}")))
    }

    /// Whether [`Module::input`] should get a copy of keys and buttons for this
    /// session, which the page gets as well. Nothing typed into a text field is
    /// copied.
    fn observes_input(&self, session: u64) -> bool {
        let _ = session;
        false
    }

    /// For a module whose capabilities need more than their parameters to be
    /// put in words.
    fn describe(&self, capability: &Capability, params: &Json) -> Result<Text, String> {
        (capability.describe)(params)
    }

    /// Whether an operation never waits for anything: such calls are answered
    /// at once, in the order the script made them.
    fn is_quick(&self, _op: &str) -> bool {
        false
    }

    /// On a thread of its own, never the window's. `op` is one of
    /// [`Self::ops`].
    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError>;

    /// The file behind an `<image>` that names one by its scope and path, under
    /// the same rules as reading it. Only for a module that has files.
    fn open(&self, source: &Json, caller: &Caller) -> Result<std::fs::File, HostError> {
        let _ = (source, caller);
        Err(HostError::invalid("there are no files here"))
    }

    /// The session ended: let go of what it held.
    fn close(&self, _session: u64) {}

    /// The plugin's window lost the keyboard.
    fn blur(&self, _session: u64) {}

    /// Whether the keys of the plugin's window should go to [`Self::input`]
    /// now instead of to the page, and with them the mouse buttons and the
    /// wheel over a box marked `capture`.
    fn wants_input(&self, _session: u64) -> bool {
        false
    }

    fn input(&self, _session: u64, _event: &InputEvent) {}
}

/// A key or mouse button in the plugin's window, while a module wants them.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    /// The key's place on the keyboard (`KeyA`, `ShiftLeft`, `Numpad1`), as
    /// browsers name it. Without repeats.
    Key { code: String, down: bool },
    /// 0 left, 1 middle, 2 right, 3 and 4 the side buttons.
    Mouse { button: u8, down: bool },
    /// Positive is away from the user.
    Wheel { lines: f32 },
}

impl InputEvent {
    /// The key's or button's name, and whether it went down.
    pub(crate) fn pressed(&self) -> Option<(String, bool)> {
        match self {
            Self::Key { code, down } => Some((code.clone(), *down)),
            Self::Mouse { button, down } => Some((format!("mouse{button}"), *down)),
            Self::Wheel { .. } => None,
        }
    }
}
