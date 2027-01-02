//! A plugin's page while it is open, in the form its manifest asks for: a
//! window of its own, a dialog over the main window, or all of that window.
//! And what it gets to hear.

use super::film::Screen;
use super::photos::{self, Job, Photos, Source};
use super::picture::Shown;
use super::reader::{Found, Reader};
use super::slider::Knob;
use super::stage::Stage;
use super::tune::Tune;
use super::view::Touch;
use super::{Leave, Plugins, draw};
use crate::state::{Main, Page, Tab};
use rune::{
    AnimationControl, CloseResponse, Cx, El, Image, Key, KeyEvent, PhysicalKey, Pixels, PointerButton, RawKeyEvent,
    SharedWindowSpec, TextEdit, TextStyle, Titlebar, Tx, WheelDelta, WindowEvent, WindowHandle, col, dom_code, el,
    icon, row,
};
use rune_kit::{MenuState, SelectState};
use sctoolbox_core::usage::Outcome;
use sctoolbox_plugins::kept::{self, Content};
use sctoolbox_plugins::manifest::Form;
use sctoolbox_plugins::module::HostError;
use sctoolbox_plugins::package::Package;
use sctoolbox_plugins::pictures::{Kind, Raster, is_moving, unreadable};
use sctoolbox_plugins::style::Paint;
use sctoolbox_plugins::tree::Node;
use sctoolbox_plugins::{InputEvent, Session, State, Stop};
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::theme::{self, BODY, DIALOG_TITLE, SMALL, SUBTITLE};
use sctoolbox_ui::widgets::{self, Action, Dialog, line, note, styled};
use sctoolbox_ui::{TEXT, frame, icons};
use serde_json::{Value as Json, json};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

const SIZE: (f32, f32) = (1000.0, 700.0);
const LEAST: (f32, f32) = (480.0, 360.0);
const DIALOG_WIDTH: f32 = 640.0;
/// Of a dialog whose page fills its room but names no height.
const DIALOG_HEIGHT: f32 = 560.0;
/// Typing ends after this.
const TYPED: Duration = Duration::from_millis(200);
const TOAST: Duration = Duration::from_secs(4);

pub struct Open {
    pub session: Arc<Session>,
    pub package: Arc<Package>,
    /// `None` in the main window.
    window: Option<WindowHandle>,
    /// What is still to be done in the window it is in.
    pub dues: Vec<Due>,
    pub page: Option<Arc<Node>>,
    pub texts: HashMap<String, Text>,
    pub knobs: HashMap<String, Knob>,
    /// What a drawing that fills its room was given.
    pub sizes: HashMap<String, (f32, f32)>,
    pub lists: HashMap<String, List>,
    pub menus: HashMap<String, MenuState>,
    pub selects: HashMap<String, SelectState>,
    /// By name, and how far out of focus; `None` is not there yet, or never.
    images: HashMap<String, HashMap<u32, Option<Seen>>>,
    /// Animations the decoder hasn't begun with.
    coming: Vec<(String, Image, Job)>,
    /// Of animations that a `paused` stops, by their node, and what they are of.
    held: RefCell<HashMap<u32, (u64, AnimationControl, Pixels)>>,
    /// The system asks for less movement.
    pub calm: Cell<bool>,
    pub photos: Photos,
    pub readers: HashMap<String, Reader>,
    /// Of them those whose text is still to be made ready.
    pub unread: Vec<String>,
    pub tunes: HashMap<String, Tune>,
    /// Of them those that are still to be decoded.
    pub untuned: Vec<String>,
    pub stages: HashMap<String, Stage>,
    /// What its own models take in memory.
    pub room_of_models: Arc<AtomicUsize>,
    /// Of them those whose model is still to be fetched.
    pub unstaged: Vec<String>,
    pub screens: HashMap<String, Screen>,
    /// Its window is out of sight.
    pub hidden: bool,
    /// What of it is still to be made or fetched.
    wanted: Vec<(String, f32)>,
    /// The size of what asked for its own.
    pub rooms: HashMap<u32, (f32, f32)>,
    /// What the pointer and the keyboard are at, for its looks.
    pub touched: HashMap<u32, Touch>,
    pub shown: Shown,
    room: (f32, f32),
    /// Where buttons and the wheel belong to a module that listens, in the
    /// window, by the place on the page.
    pub captures: HashMap<Vec<usize>, [f32; 4]>,
    pointer: (f32, f32),
    toast: Option<(u64, String, String)>,
    toasts: u64,
}

#[derive(Default)]
pub struct List {
    pub shown: Range<usize>,
    goal: Option<Goal>,
}

/// Where a list should go; `turn` makes it another wish for the same row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Goal {
    row: usize,
    /// To the upper end, not just into sight.
    top: bool,
    turn: i64,
}

impl Goal {
    fn of(node: &Node) -> Option<Self> {
        if let Some(row) = node.count("scrollTo") {
            return Some(Self { row, top: false, turn: 0 });
        }
        let goal = node.props.get("scrollTo")?;
        let row = goal["row"].as_f64().filter(|row| row.is_finite())?.clamp(0.0, 1e9) as usize;
        Some(Self { row, top: goal["align"] == "top", turn: goal["turn"].as_f64().unwrap_or_default() as i64 })
    }
}

pub enum Due {
    /// The page moves, though nobody pressed anything.
    Move,
    /// A list goes to a row, once it has any.
    Row(String, Goal),
    /// A text goes to its line.
    Line(String),
    Found(String, Found),
}

/// A picture of a page.
struct Seen {
    pixels: Pixels,
    /// Its first picture, where it is an animation.
    still: Option<Pixels>,
}

impl Seen {
    fn moving(image: &Image) -> Self {
        let stop = AnimationControl::new();
        stop.pause();
        Self { pixels: image.pixels().clone(), still: image.is_animated().then(|| image.controlled(&stop)) }
    }
}

impl From<Pixels> for Seen {
    fn from(pixels: Pixels) -> Self {
        Self { pixels, still: None }
    }
}

/// What a thread made of a picture's file.
enum Made {
    Still(Pixels),
    Moving(Vec<u8>),
}

/// A text field: what is typed is the app's, until the plugin sets another
/// value.
#[derive(Default)]
pub struct Text {
    pub edit: TextEdit,
    given: String,
    /// What the plugin was told and hasn't answered yet.
    told: VecDeque<String>,
    turn: u64,
}

impl Text {
    fn give(&mut self, value: &str) {
        if value == self.given {
            return;
        }
        self.given = value.into();
        // Its answer to something typed a moment ago is no wish of its own.
        if let Some(at) = self.told.iter().position(|told| told == value) {
            self.told.drain(..=at);
        } else {
            self.told.clear();
            if self.edit.text != value {
                self.edit.replace_text(value);
            }
        }
    }

    fn is_untold(&self) -> bool {
        self.told.back().unwrap_or(&self.given) != &self.edit.text
    }

    fn tell(&mut self) -> String {
        let value = self.edit.text.clone();
        if self.told.back() != Some(&value) {
            self.told.push_back(value.clone());
            self.told.truncate(100);
        }
        value
    }
}

/// The longest side of a picture from the net, in pixels.
const NET_SIDE: u32 = 2048;

/// A drawing, this wide.
pub fn vector(bytes: &[u8], width: u32) -> Option<Raster> {
    let (width, height, rgba) =
        matches!(Kind::of(bytes)?, Kind::Svg).then(|| rune::image::svg_rgba(bytes, width).ok())??;
    Some(Raster { width, height, rgba })
}

pub fn raster(bytes: &[u8]) -> Option<Raster> {
    use sctoolbox_plugins::canvas::{IMAGE_PIXELS, IMAGE_SIDE};
    let (width, height, rgba) = match Kind::of(bytes)? {
        Kind::Svg => rune::image::svg_rgba(bytes, 1024).ok()?,
        Kind::Raster => rune::image::decode_embedded_raster_rgba(bytes, IMAGE_SIDE, u64::from(IMAGE_PIXELS))?,
    };
    Some(Raster { width, height, rgba })
}

fn pixels(Raster { width, height, rgba }: Raster) -> Pixels {
    Pixels::from_rgba(width, height, rgba)
}

fn key(id: &str) -> String {
    format!("plugin:{id}")
}

pub fn id_of(key: Option<&str>) -> Option<&str> {
    key?.strip_prefix("plugin:")
}

impl Open {
    /// It isn't in the main one.
    pub fn has_window(&self) -> bool {
        self.window.is_some()
    }

    pub fn form(&self) -> Form {
        self.package.manifest.view.kind
    }

    /// The height of its dialog; `None` is that of the page.
    fn height(&self) -> Option<f32> {
        let filled = self.page.as_ref().is_some_and(|page| page.kind == "list" || draw::fills(page));
        self.package.manifest.view.height.or(filled.then_some(DIALOG_HEIGHT))
    }

    pub fn natural(&self) -> bool {
        self.form() == Form::Dialog && self.height().is_none()
    }

    pub(super) fn new(session: Arc<Session>, package: Arc<Package>, photos: Photos) -> Self {
        Self {
            session,
            package,
            window: None,
            dues: Vec::new(),
            page: None,
            texts: HashMap::new(),
            knobs: HashMap::new(),
            sizes: HashMap::new(),
            lists: HashMap::new(),
            menus: HashMap::new(),
            selects: HashMap::new(),
            images: HashMap::new(),
            coming: Vec::new(),
            held: RefCell::default(),
            calm: Cell::new(false),
            wanted: Vec::new(),
            photos,
            readers: HashMap::new(),
            unread: Vec::new(),
            tunes: HashMap::new(),
            untuned: Vec::new(),
            stages: HashMap::new(),
            room_of_models: Arc::default(),
            unstaged: Vec::new(),
            screens: HashMap::new(),
            hidden: false,
            rooms: HashMap::new(),
            touched: HashMap::new(),
            shown: Shown::default(),
            room: (0.0, 0.0),
            captures: HashMap::new(),
            pointer: (-1.0, -1.0),
            toast: None,
            toasts: 0,
        }
    }

    /// Takes over the newest page.
    pub(super) fn refresh(&mut self) {
        let page = self.session.page().filter(|page| !self.page.as_ref().is_some_and(|shown| Arc::ptr_eq(shown, page)));
        if let Some(page) = page {
            let before = self.page.take();
            self.look_at(&page, before.as_deref());
            self.photos.follow(&page);
            self.captures.retain(|place, _| draw::at(&page, place).is_some_and(|node| node.flag("capture")));
            self.page = Some(page);
            self.forget_images();
            self.forget_readers();
        }
        for name in self.session.take_images() {
            self.load(&name, 0.0);
        }
    }

    fn look_at(&mut self, node: &Node, before: Option<&Node>) {
        let key = node.text("key");
        match node.kind.as_str() {
            "input" => self.texts.entry(key.into()).or_default().give(node.text("value")),
            "slider" => {
                let value = node.amount("value").unwrap_or_default();
                self.knobs.entry(key.into()).or_default().give(value);
            }
            "image" if Source::of(node).is_none() => self.load(node.text("asset"), 0.0),
            "code" => {
                let given = self.readers.entry(key.into()).or_default().give(node);
                self.unread.extend(given.text.then(|| key.to_string()));
                self.dues.extend(given.line.then(|| Due::Line(key.into())));
            }
            "audio" => {
                let new = self.tunes.entry(key.into()).or_default().give(node);
                self.untuned.extend(new.then(|| key.to_string()));
            }
            "video" => {
                self.load(node.text("poster"), 0.0);
                self.screens.entry(key.into()).or_default().give(node);
            }
            "model" => {
                let new = self.stages.entry(key.into()).or_default().give(node);
                self.unstaged.extend(new.then(|| key.to_string()));
            }
            "list" => {
                let goal = Goal::of(node);
                let list = self.lists.entry(key.into()).or_default();
                if goal != list.goal {
                    list.goal = goal;
                    self.dues.retain(|due| !matches!(due, Due::Row(list, _) if list == key));
                    self.dues.extend(goal.map(|goal| Due::Row(key.into(), goal)));
                }
            }
            _ => {}
        }
        for paint in node.style.iter().flat_map(|style| style.background.iter().flatten()) {
            if let Paint::Image { asset, blur, .. } = paint {
                self.load(asset, *blur);
            }
        }
        // What is the same as before was looked at then.
        for child in &node.children {
            let same = |old: &Arc<Node>| Arc::ptr_eq(old, child);
            if !before.is_some_and(|before| before.children.iter().any(same)) {
                let old = before.and_then(|before| before.children.iter().find(|old| old.id == child.id));
                self.look_at(child, old.map(|old| &**old));
            }
        }
    }

    fn load(&mut self, name: &str, blur: f32) {
        let known = self.images.entry(name.into()).or_default();
        if name.is_empty() || known.contains_key(&blur.to_bits()) {
            return;
        }
        // Out of focus takes a moment, also for one of the package, and so does a
        // large one.
        let large = || self.package.asset_size(name).is_some_and(|size| size > 256 << 10);
        let now = if name.contains("://") || blur > 0.0 || kept::is_name(name) || large() {
            self.wanted.push((name.into(), blur));
            None
        } else {
            match self.package.asset(name).map_err(HostError::failed) {
                Ok(bytes) if is_moving(&bytes) => {
                    self.wanted.push((name.into(), blur));
                    None
                }
                bytes => {
                    let made = bytes.and_then(|bytes| raster(&bytes).ok_or_else(|| unreadable(&bytes)));
                    made.inspect_err(|error| self.session.warn(format!("picture {name}: {error}"))).ok().map(pixels)
                }
            }
        };
        known.insert(blur.to_bits(), now.map(Seen::from));
    }

    fn seen(&self, name: &str, blur: f32) -> Option<&Seen> {
        self.images.get(name)?.get(&blur.to_bits())?.as_ref()
    }

    pub fn image(&self, name: &str, blur: f32) -> Option<&Pixels> {
        let seen = self.seen(name, blur)?;
        Some(seen.still.as_ref().filter(|_| self.calm.get()).unwrap_or(&seen.pixels))
    }

    /// As [`Open::image`], for an `<image>`, which can stop it.
    pub fn image_of(&self, node: &Node) -> Option<Pixels> {
        let seen = self.seen(node.text("asset"), 0.0)?;
        Some(self.held(node, &seen.pixels, seen.still.is_some()))
    }

    /// The animation as this node shows it: where it was when it was stopped.
    pub fn held(&self, node: &Node, pixels: &Pixels, moves: bool) -> Pixels {
        if !moves || !(self.calm.get() || node.props.contains_key("paused")) {
            return pixels.clone();
        }
        let (mut held, of) = (self.held.borrow_mut(), pixels.signature().0);
        if held.get(&node.id).is_none_or(|(before, ..)| *before != of) {
            let control = AnimationControl::new();
            let own = pixels.with_animation_control(&control);
            held.insert(node.id, (of, control, own));
        }
        let (_, control, own) = &held[&node.id];
        if self.calm.get() || node.flag("paused") {
            control.pause()
        } else {
            control.play()
        }
        own.clone()
    }

    /// The decoder is ready with an animation, or says that it can't be.
    pub fn arrived(&mut self) {
        let Self { coming, images, session, .. } = self;
        coming.retain(|(name, image, _)| {
            if let Some(error) = image.error() {
                session.warn(format!("picture {name}: {error}"));
            } else if !image.is_ready() {
                return true;
            } else if let Some(known) = images.get_mut(name) {
                known.insert(0.0_f32.to_bits(), Some(Seen::moving(image)));
            }
            false
        });
    }

    /// Of those from the net only what the page shows, once there are many.
    fn forget_images(&mut self) {
        const MANY: usize = 100;
        fn shown<'a>(node: &'a Node, names: &mut HashSet<&'a str>) {
            match node.kind.as_str() {
                "image" => _ = names.insert(node.text("asset")),
                "video" => _ = names.insert(node.text("poster")),
                _ => {}
            }
            let paints = node.style.iter().flat_map(|style| style.background.iter().flatten());
            names.extend(paints.filter_map(|paint| match paint {
                Paint::Image { asset, .. } => Some(asset.as_str()),
                _ => None,
            }));
            node.children.iter().for_each(|child| shown(child, names));
        }
        if let Some(page) = self.page.as_deref().filter(|_| self.images.len() > MANY) {
            let mut names = HashSet::new();
            shown(page, &mut names);
            self.images
                .retain(|name, _| names.contains(name.as_str()) || !(name.contains("://") || kept::is_name(name)));
        }
    }

    /// Does what it can of what is due. For a turn of the window it is in.
    fn settle(&mut self, tx: &mut Tx) -> bool {
        let mut done = false;
        for due in std::mem::take(&mut self.dues) {
            let over = match &due {
                Due::Move => {
                    tx.animated();
                    true
                }
                Due::Row(list, goal) => {
                    let shown = self.lists.get(list).is_some_and(|list| !list.shown.is_empty());
                    if shown && goal.top {
                        let node = |node: &Node| node.kind == "list" && node.text("key") == list;
                        let list = self.page.as_ref().and_then(|page| page.find(&node));
                        if let Some(list) = list {
                            let above = draw::above(list, goal.row);
                            tx.scroll_to(draw::scroller(self.package.manifest.id.as_str(), list), 0.0, above);
                        }
                    } else if shown {
                        tx.scroll_into_view_in(list.clone(), draw::row_key(goal.row));
                    }
                    shown
                }
                Due::Line(key) => self.reader_line(key, tx),
                Due::Found(key, found) => self.reader_found(key, found, tx),
            };
            if over {
                done = true;
            } else {
                self.dues.push(due);
            }
        }
        done
    }

    /// An update is the main window's turn; a window of its own has `poll`,
    /// right after.
    fn settle_inside(&mut self, tx: &mut Tx) {
        if self.window.is_none() {
            self.settle(tx);
        }
    }

    /// A long text is not kept for a page that doesn't show it.
    fn forget_readers(&mut self) {
        let Some(page) = &self.page else { return };
        self.readers.retain(|key, _| page.find(&|node| node.kind == "code" && node.text("key") == key).is_some());
        self.tunes.retain(|key, _| page.find(&|node| node.kind == "audio" && node.text("key") == key).is_some());
        self.stages.retain(|key, _| page.find(&|node| node.kind == "model" && node.text("key") == key).is_some());
        self.screens.retain(|key, _| page.find(&|node| node.kind == "video" && node.text("key") == key).is_some());
        self.held.get_mut().retain(|id, _| page.find(&|node| node.id == *id).is_some());
    }

    /// The room its page was given.
    pub fn sized(&mut self, width: f32, height: f32) {
        if self.room != (width, height) {
            self.room = (width, height);
            self.session.resize(width, height);
        }
    }

    /// Whether these rows are new to the plugin.
    /// Other rows than before?
    pub fn sees(&mut self, key: &str, rows: Range<usize>) -> bool {
        let list = self.lists.entry(key.into()).or_default();
        let other = list.shown != rows;
        if other {
            self.session.rows(key, rows.start, rows.end);
            list.shown = rows;
        }
        other
    }

    fn captured(&self) -> bool {
        let (x, y) = self.pointer;
        self.captures.values().any(|[left, top, w, h]| (*left..left + w).contains(&x) && (*top..top + h).contains(&y))
    }
}

/// From where a page is opened.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// A full page takes the place of everything.
    List,
    /// A full page opens beside the navigation.
    Navigation,
    /// It was open.
    Again,
}

impl Main {
    /// Does what is due now that something came or was laid out.
    pub fn plugin_settle(&self, id: &str) {
        let (Some(handle), id) = (self.handle.clone(), id.to_string()) else { return };
        handle.update(move |app: &mut Main, tx| {
            if let Some(open) = app.plugins.open.get_mut(&id) {
                open.settle_inside(tx);
            }
        });
    }

    /// For the session of a page: looks at it again when it has something new.
    pub(super) fn wake(&self, id: &str) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let (handle, own) = (self.handle.clone()?, id.to_string());
        Some(Arc::new(move || {
            let own = own.clone();
            handle.update(move |app, tx| {
                if let Some(open) = app.plugins.open.get_mut(&own) {
                    let before = open.page.clone();
                    open.refresh();
                    // Entrances and changes are only seen where something was
                    // pressed; here the plugin asked for them.
                    let moves = |page: &Option<Arc<Node>>| page.as_ref().is_some_and(|page| page.moves);
                    if moves(&before) || moves(&open.page) {
                        open.dues.push(Due::Move);
                    }
                    open.settle_inside(tx);
                    app.plugin_pictures(&own);
                    app.plugin_photos(&own);
                    app.plugin_readers(&own);
                    app.plugin_tunes(&own);
                    app.plugin_stages(&own);
                    app.plugin_films();
                }
            });
        }))
    }

    /// Starts the plugin's page anew, where it is.
    pub fn open_plugin(&mut self, id: &str, tx: &mut Tx) {
        self.show_plugin(id, Way::Again, tx);
    }

    /// Opens the plugin's page, or shows it again.
    pub fn show_plugin(&mut self, id: &str, way: Way, tx: &mut Tx) {
        let (Some(store), Some(wake)) = (self.plugins.store.clone(), self.wake(id)) else { return };
        let package = self.plugins.item(id).and_then(|item| item.package.clone());
        let Some(package) = package else { return };
        let form = self.plugins.open.get(id).map_or(package.manifest.view.kind, Open::form);
        let taken = match form {
            Form::Window => None,
            Form::Full => self.plugins.full.clone(),
            Form::Dialog => self.plugins.over.clone(),
        };
        if let Some(other) = taken.filter(|other| other != id && self.is_unsaved(other)) {
            self.leaves(&other, Leave::Show(id.into(), way), tx);
            return;
        }
        // A window takes no other page's place.
        if way != Way::Again && form != Form::Window {
            self.plugins.entered = id.into();
        }
        let running = self.plugins.open.get(id).map(|open| (open.session.state(), open.form()));
        if let Some((State::Starting | State::Running, form)) = running {
            if form == Form::Window {
                tx.focus_window(key(id));
            } else {
                self.show_inside(id, form, way);
            }
            return;
        }
        if id == "game-doctor" {
            self.usage.count("auto_scan_issues", Outcome::Begun, None);
        }
        let name = id.to_string();
        let view = package.manifest.view;
        let size = (view.width.unwrap_or(SIZE.0), view.height.unwrap_or(SIZE.1));
        let title = package.manifest.name.get(i18n::locale().id).to_string();
        let left = store.clone();
        self.run(
            move || store.page(&name, wake).map(|session| (name, session)),
            move |app, result, tx| match result {
                // Another one was opened meanwhile, which has the place now.
                Ok((id, session)) if way != Way::Again && view.kind != Form::Window && app.plugins.entered != id => {
                    left.leave(&id, session);
                }
                Ok((id, session)) => {
                    session.focus(true);
                    let mut open = Open::new(session, package, app.plugins.photos.page());
                    open.refresh();
                    if view.kind == Form::Window {
                        let window = app.plugins.open.remove(&id).and_then(|old| old.window.clone());
                        open.window = Some(window.unwrap_or_else(|| tx.open_shared_window(spec(&id, title, size))));
                        app.plugins.full.take_if(|full| *full == id);
                        app.plugins.over.take_if(|over| *over == id);
                    } else {
                        app.show_inside(&id, view.kind, way);
                        // A version before may have had a window.
                        let old = app.plugins.open.remove(&id);
                        if let Some(window) = old.and_then(|old| old.window.clone()) {
                            window.close();
                        }
                    }
                    app.plugins.open.insert(id.clone(), open);
                    app.plugin_pictures(&id);
                    app.plugin_photos(&id);
                    app.plugin_readers(&id);
                    app.plugin_tunes(&id);
                    app.plugin_stages(&id);
                    app.plugin_films();
                }
                Err(error) => {
                    app.notice = Some(t::plugins::not_started(&error));
                }
            },
        );
    }

    /// Makes what its page waits for, away from this thread.
    pub(super) fn plugin_pictures(&mut self, id: &str) {
        let (Some(store), Some(handle)) = (self.plugins.store.clone(), self.handle.clone()) else { return };
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        for (name, blur) in std::mem::take(&mut open.wanted) {
            let (handle, id, asset, session) = (handle.clone(), id.to_string(), name.clone(), open.session.clone());
            let (jobs, package) = (self.jobs.clone(), open.package.clone());
            jobs.fetch_add(1, Relaxed);
            let of_page = session.clone();
            let waker = handle.clone();
            let made = move |made: Result<Made, HostError>| {
                if let Err(error) = &made {
                    session.warn(format!("picture {asset}: {error}"));
                }
                handle.update(move |app: &mut Main, _| {
                    jobs.fetch_sub(1, Relaxed);
                    let open = app.plugins.open.get_mut(&id).filter(|open| Arc::ptr_eq(&open.session, &session));
                    let Some(open) = open else { return };
                    match made {
                        Ok(Made::Moving(bytes)) => {
                            let image = open.photos.animation(|| photos::cache(&waker), bytes);
                            open.coming.push((asset, image, Job::new(&jobs)));
                            open.arrived();
                        }
                        made => {
                            let Some(known) = open.images.get_mut(&asset) else { return };
                            let Ok(Made::Still(pixels)) = made else { return };
                            known.insert(blur.to_bits(), Some(pixels.into()));
                        }
                    }
                });
            };
            let still =
                move |raster: Raster| Made::Still(pixels(if blur > 0.0 { raster.blurred(blur) } else { raster }));
            // Out of focus nobody sees it move.
            let readable = move |bytes: Vec<u8>, side: Option<u32>| {
                if blur <= 0.0 && is_moving(&bytes) {
                    return Ok(Made::Moving(bytes));
                }
                let raster = raster(&bytes).ok_or_else(|| unreadable(&bytes))?;
                Ok(still(match side {
                    Some(side) => raster.within(side),
                    None => raster,
                }))
            };
            if kept::is_name(&name) {
                let found = match of_page.kept(&name) {
                    Some(Content::Image(raster)) => Ok(raster),
                    _ => Err(HostError::failed("the page has no such picture, or no longer")),
                };
                std::thread::spawn(move || made(found.map(|raster| still(Arc::unwrap_or_clone(raster)))));
            } else if name.contains("://") {
                store.picture(&of_page, &name, move |bytes| {
                    made(bytes.and_then(|bytes| readable(bytes, Some(NET_SIDE))));
                });
            } else {
                let read = move || readable(package.asset(&name).map_err(HostError::failed)?, None);
                std::thread::spawn(move || made(read()));
            }
        }
    }

    /// The one in the main window that the user has before them.
    pub fn plugin_in_front(&self) -> Option<&String> {
        let Plugins { full, over, .. } = &self.plugins;
        over.as_ref().or_else(|| full.as_ref().filter(|full| self.plugin_is_shown(full)))
    }

    /// Whether it is in the main window now, maybe behind a dialog.
    pub(super) fn plugin_is_shown(&self, id: &str) -> bool {
        let Plugins { full, over, beside, .. } = &self.plugins;
        let tab = if *beside { Tab::Pinned } else { Tab::Plugins };
        over.as_deref() == Some(id) || (self.tab == tab && full.as_deref() == Some(id))
    }

    /// It may still have something to do.
    fn leave_plugin(&mut self, id: &str) -> Option<Open> {
        let open = self.plugins.open.remove(id)?;
        // Nothing is left to ask about. An update that waited for that can go in.
        for (other, leave) in std::mem::take(&mut self.plugins.unsaved) {
            match leave {
                _ if other != id => self.plugins.unsaved.push_back((other, leave)),
                Leave::Install(offer) => self.install_now(*offer),
                Leave::Update(installer) => self.run_installer(installer),
                _ => {}
            }
        }
        if let Some(store) = &self.plugins.store {
            store.leave(id, open.session.clone());
        }
        Some(open)
    }

    /// There is room for two in the main window: a full page, and a dialog over
    /// that or any other page.
    fn show_inside(&mut self, id: &str, form: Form, way: Way) {
        let Plugins { full, over, .. } = &mut self.plugins;
        let (slot, rest) = if form == Form::Full { (full, over) } else { (over, full) };
        rest.take_if(|rest| rest == id);
        let before = slot.replace(id.into());
        let again = before.as_deref() == Some(id) && way == Way::Again;
        if let Some(other) = before.filter(|other| other != id) {
            self.leave_plugin(&other);
        }
        // An update doesn't bring a page before the user that they had left.
        if form == Form::Full && !again {
            self.plugins.beside = way == Way::Navigation;
            let tab = if self.plugins.beside { Tab::Pinned } else { Tab::Plugins };
            if self.tab != Tab::Pinned {
                self.plugins.from = self.tab;
            }
            self.last_tab = std::mem::replace(&mut self.tab, tab);
        }
    }

    pub(super) fn is_unsaved(&self, id: &str) -> bool {
        self.plugins.open.get(id).is_some_and(|open| open.session.unsaved())
    }

    /// Asks first where the user would lose changes.
    pub(super) fn leaves(&mut self, id: &str, leave: Leave, tx: &mut Tx) {
        if self.is_unsaved(id) {
            self.ask_unsaved(id, leave);
        } else {
            self.leave_now(id, leave, tx);
        }
    }

    /// What the user does now is asked about first. Updates wait their turn.
    fn ask_unsaved(&mut self, id: &str, leave: Leave) {
        let unsaved = &mut self.plugins.unsaved;
        // Of each kind only the last; one never takes the place of another.
        let waits = |leave: &Leave| match leave {
            Leave::Install(_) => Some("plugin"),
            Leave::Update(_) => Some("app"),
            _ => None,
        };
        unsaved.retain(|(other, before)| other != id || waits(before) != waits(&leave));
        if waits(&leave).is_some() {
            unsaved.push_back((id.into(), leave));
        } else {
            unsaved.push_front((id.into(), leave));
        }
    }

    /// Which page to ask about in the main window or, where that is about to
    /// close, in the plugin's own: `here`.
    pub(super) fn unsaved_at(&self, here: Option<&str>) -> Option<usize> {
        self.plugins.unsaved.iter().position(|(id, leave)| {
            let windowed = self.plugins.open.get(id).is_some_and(|open| open.form() == Form::Window);
            here == (windowed && matches!(leave, Leave::Close(_))).then_some(&**id)
        })
    }

    /// The user goes on with the page instead.
    pub(super) fn stay(&mut self, here: Option<&str>) {
        let asked = self.unsaved_at(here).and_then(|at| self.plugins.unsaved.remove(at));
        if let Some((_, Leave::Update(_))) = asked {
            self.put_off_update();
        }
    }

    pub(super) fn leave_now(&mut self, id: &str, leave: Leave, tx: &mut Tx) {
        match leave {
            Leave::Close(to) => {
                self.close_plugin(id);
                self.tab = to.unwrap_or(self.tab);
            }
            Leave::Show(other, way) => {
                self.close_plugin(id);
                self.show_plugin(&other, way, tx);
            }
            Leave::Install(offer) => self.install_now(*offer),
            Leave::TurnOff => self.turn_off(id),
            Leave::Remove => {
                self.close_plugin(id);
                let id = id.to_string();
                self.change_plugins(move |store| store.remove(&id));
            }
            Leave::Unpin => self.unpin(id),
            Leave::Serving => {
                self.close_plugin(id);
                self.show_serving(tx);
            }
            Leave::Choose => {
                self.close_plugin(id);
                self.carry_out(tx);
            }
            Leave::Update(installer) => {
                self.close_plugin(id);
                self.run_installer(installer);
            }
            Leave::Quit => {
                self.close_plugin(id);
                if self.may_quit() == CloseResponse::Close {
                    tx.quit();
                }
            }
        }
    }

    /// Whether the main window may close: no page has unsaved changes.
    pub fn may_quit(&mut self) -> CloseResponse {
        if self.may_end(|| Leave::Quit) { CloseResponse::Close } else { CloseResponse::Defer }
    }

    /// The same for something else that ends the program, which then waits for
    /// the answer.
    pub fn may_end(&mut self, leave: impl FnOnce() -> Leave) -> bool {
        let unsaved = self.plugins.open.iter().find(|(_, open)| open.session.unsaved()).map(|(id, _)| id.clone());
        if let Some(id) = &unsaved {
            self.ask_unsaved(id, leave());
        }
        unsaved.is_none()
    }

    /// Closes the page; what the plugin does in the background goes on.
    pub fn close_plugin(&mut self, id: &str) {
        self.plugins.full.take_if(|full| full == id);
        self.plugins.over.take_if(|over| over == id);
        if let Some(window) = self.leave_plugin(id).and_then(|open| open.window.clone()) {
            window.close();
        }
    }

    /// Runs a handler of a page. `pressed`: see [`Session::press`].
    pub fn plugin_press(&mut self, id: &str, handler: Option<u64>, args: Vec<Json>, pressed: bool) {
        // What was typed just before a button is known to what the button does.
        let untold = self.plugins.open.get(id).into_iter().flat_map(|open| &open.texts);
        let untold = untold.filter(|(_, text)| pressed && text.is_untold()).map(|(field, _)| field.clone());
        for field in untold.collect::<Vec<_>>() {
            self.tell_text(id, &field, "onChange", |_| true);
        }
        if let (Some(open), Some(handler)) = (self.plugins.open.get(id), handler) {
            open.session.press(handler, args, pressed);
        }
    }

    /// The field's text, for a plugin that closed as well.
    pub fn plugin_text(&mut self, id: &str, field: &str) -> &mut TextEdit {
        match self.plugins.open.get_mut(id) {
            Some(open) => &mut open.texts.entry(field.into()).or_default().edit,
            None => &mut self.plugins.search,
        }
    }

    /// Tells the plugin once the typing stops.
    pub fn plugin_typed(&mut self, id: &str, field: &str) {
        let Some(text) = self.plugins.open.get_mut(id).and_then(|open| open.texts.get_mut(field)) else { return };
        text.turn += 1;
        let (id, field, turn) = (id.to_string(), field.to_string(), text.turn);
        self.run(
            || std::thread::sleep(TYPED),
            move |app, (), _| app.tell_text(&id, &field, "onChange", |text| text.turn == turn),
        );
    }

    /// Enter: at once, and the change before it if that still waits.
    pub fn plugin_submit(&mut self, id: &str, field: &str) {
        self.tell_text(id, field, "onChange", |text| text.edit.text != text.given);
        self.tell_text(id, field, "onSubmit", |_| true);
    }

    fn tell_text(&mut self, id: &str, field: &str, handler: &str, due: impl FnOnce(&Text) -> bool) {
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        let Some(text) = open.texts.get_mut(field).filter(|text| due(text)) else { return };
        text.turn += 1;
        // The page may have been drawn anew since.
        let is_field = |node: &Node| node.kind == "input" && node.text("key") == field;
        let handler = open.page.as_ref().and_then(|page| page.find(&is_field)?.handler(handler));
        if let Some(handler) = handler {
            open.session.press(handler, vec![json!(text.tell())], true);
        }
    }

    pub fn plugin_toast(&mut self, id: &str, message: String, tone: String) {
        let Some(open) = self.plugins.open.get_mut(id) else {
            self.notice = Some(message);
            return;
        };
        open.toasts += 1;
        let turn = open.toasts;
        open.toast = Some((turn, message, tone));
        let id = id.to_string();
        self.run(
            || std::thread::sleep(TOAST),
            move |app, (), _| {
                if let Some(open) = app.plugins.open.get_mut(&id) {
                    open.toast.take_if(|(shown, ..)| *shown == turn);
                }
            },
        );
    }

    /// A key that nothing on the page took.
    pub fn plugin_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        let finds = matches!(&event.key, Key::Command(key) if key.eq_ignore_ascii_case(&'f'));
        let id = id_of(tx.window_key()).map(str::to_string).or_else(|| self.plugin_in_front().cloned());
        finds && id.is_some_and(|id| self.reader_find(&id, tx))
    }

    /// Everything that happens in a window with a plugin's page comes through
    /// here first, for the main window too: `true` keeps it from the page.
    pub fn plugin_event(&mut self, event: &WindowEvent, tx: &mut Tx) -> bool {
        let own = id_of(tx.window_key()).map(str::to_string);
        if let (None, WindowEvent::Focused(focused)) = (&own, event) {
            self.plugins.away = !focused;
        }
        let id = own.or_else(|| self.plugin_in_front().cloned());
        let Some(open) = id.and_then(|id| self.plugins.open.get_mut(&id)) else {
            tx.live_only();
            return false;
        };
        match event {
            WindowEvent::Focused(focused) => open.session.focus(*focused),
            WindowEvent::PointerMoved { x, y, .. } => open.pointer = (*x, *y),
            _ => {}
        }
        let (wants, observes) = (open.session.wants_input(), open.session.observes_input());
        let heard = (wants || observes).then(|| input_event(event)).flatten();
        let Some(heard) = heard else {
            // Nothing here changes what is drawn.
            tx.live_only();
            return false;
        };
        let keyboard = matches!(heard, InputEvent::Key { .. });
        let taken = wants && (keyboard || open.captured());
        if taken || observes {
            open.session.input(&heard, tx.text_focused() && !taken);
        }
        taken
    }
}

fn input_event(event: &WindowEvent) -> Option<InputEvent> {
    match event {
        WindowEvent::Key(RawKeyEvent { physical_key: PhysicalKey::Code(code), pressed, repeat: false, .. }) => {
            Some(InputEvent::Key { code: dom_code(*code)?.into(), down: *pressed })
        }
        WindowEvent::PointerButton { button, pressed, .. } => {
            let button = match button {
                PointerButton::Primary => 0,
                PointerButton::Middle => 1,
                PointerButton::Secondary => 2,
                PointerButton::Back => 3,
                PointerButton::Forward => 4,
                PointerButton::Other(number) => u8::try_from(*number).ok()?,
                _ => return None,
            };
            Some(InputEvent::Mouse { button, down: *pressed })
        }
        WindowEvent::Wheel { delta, .. } => {
            let lines = match delta {
                WheelDelta::Lines { dy, .. } => *dy,
                WheelDelta::Points { dy, .. } => dy / 40.0,
                _ => return None,
            };
            (lines != 0.0).then_some(InputEvent::Wheel { lines })
        }
        _ => None,
    }
}

fn spec(id: &str, title: String, size: (f32, f32)) -> SharedWindowSpec<Main> {
    let titlebar = Titlebar::new(frame::TITLEBAR).own_frame(true).controls(!cfg!(target_os = "linux"));
    SharedWindowSpec::new(key(id), title, size, view)
        .min_size((LEAST.0.min(size.0), LEAST.1.min(size.1)))
        .titlebar(titlebar)
        .font_smoothing(TEXT)
        .on_window_event(Main::plugin_event)
        .on_key(Main::plugin_key)
        .on_visibility(Main::plugin_visible)
        .poll(|app, _, tx| {
            let open = id_of(tx.window_key()).and_then(|id| app.plugins.open.get_mut(id));
            open.is_some_and(|open| open.settle(tx))
        })
        .on_close(|app, tx| {
            let id = id_of(tx.window_key()).unwrap_or_default().to_string();
            // Its next version may have its page somewhere else.
            if app.plugins.open.get(&id).is_some_and(|open| open.form() == Form::Window) {
                app.leave_plugin(&id);
            }
        })
        .on_close_request(|app, tx| {
            let id = id_of(tx.window_key()).unwrap_or_default().to_string();
            if !app.is_unsaved(&id) {
                return CloseResponse::Close;
            }
            app.leaves(&id, Leave::Close(None), tx);
            CloseResponse::Defer
        })
}

fn view(app: &Main, cx: &mut Cx<Main>) -> El {
    let id = id_of(cx.window_key()).unwrap_or_default().to_string();
    window(app, &id, cx)
}

/// The whole window of a plugin.
pub fn window(app: &Main, id: &str, cx: &mut Cx<Main>) -> El {
    let mut page = Page {
        k: theme::kit(),
        layer: Vec::new(),
        window: cx.window_size(),
        now: cx.unix_ms(),
        wake: None,
        calm: cx.is_reduced_motion(),
    };
    let Some(open) = app.plugins.open.get(id) else { return el() };
    let content = content(id, open, &mut page);
    super::pin_question(app, &mut page, Some(id));
    super::unsaved_question(app, &mut page, Some(id));
    super::telemetry_question(app, &mut page, Some(id));
    super::server_question(app, &mut page, Some(id));
    if let Some(time) = page.wake {
        cx.wake_at_unix(time);
    }
    frame::window(cx, head(open, BODY).children(stop_button(id, open)), content, page.layer)
}

/// The page that fills the main window, with its title bar.
pub fn full(app: &Main, page: &mut Page) -> Option<(El, El)> {
    let id = app.plugins.full.as_ref().filter(|_| app.tab == Tab::Plugins && !app.plugins.beside)?;
    let open = app.plugins.open.get(id)?;
    let own = id.clone();
    let back = frame::back_head("", move |app: &mut Main, tx| {
        let from = app.plugins.from;
        app.leaves(&own, Leave::Close(Some(from)), tx);
    });
    let head = row().center_y().child(back.key("way")).child(head(open, BODY).key("plugin").grow(1.0).min_w(0.0));
    Some((head, content(id, open, page)))
}

/// The page in a dialog over the main window's.
pub fn dialog(app: &Main, page: &mut Page) {
    let Some(id) = &app.plugins.over else { return };
    let Some(open) = app.plugins.open.get(id) else { return };
    // Its menus, messages and dialogs open over it.
    let below = std::mem::take(&mut page.layer);
    let content = content(id, open, page);
    let above = std::mem::replace(&mut page.layer, below);
    let height = open.height().map(|height| height.min(page.window.1 - 72.0));
    let content = match &open.page {
        Some(tree) if height.is_some() => draw::stretched(content, tree),
        None if height.is_some() => content.grow(1.0).min_h(0.0),
        _ => content,
    };
    let own = id.clone();
    let back = widgets::back_button(move |app: &mut Main, tx| app.leaves(&own, Leave::Close(None), tx)).ml(-1.0);
    let title = row().w_full().center_y().gap(10.0).child(back).child(head(open, DIALOG_TITLE).grow(1.0).min_w(0.0));
    let width = open.package.manifest.view.width.unwrap_or(DIALOG_WIDTH).min(page.window.0 - 48.0);
    let mut dialog = Dialog::with_title(format!("plugin-{id}"), title, width);
    if open.page.is_some() && !matches!(open.session.state(), State::Stopped(_)) {
        dialog = dialog.margin_inside(draw::EDGE);
    }
    if let Some(height) = height {
        dialog = dialog.height(height);
    }
    let own = id.clone();
    let close = move |app: &mut Main| {
        if app.is_unsaved(&own) {
            app.ask_unsaved(&own, Leave::Close(None));
        } else {
            app.close_plugin(&own);
        }
    };
    page.layer.push(dialog.child(content).build(page.window, close));
    page.layer.extend(above);
}

/// The name, and whether it listens.
pub fn head(open: &Open, style: TextStyle) -> El {
    let manifest = &open.package.manifest;
    let name = line(manifest.name.get(i18n::locale().id), style, theme::ink()).key("name");
    let listens = open.session.listening().then(|| {
        let text = t::plugins::listening();
        row()
            .key("listening")
            .center_y()
            .gap(6.0)
            .px(10.0)
            .h(24.0)
            .radius(12.0)
            .fill(theme::bad().alpha(0.35))
            .help(t::plugins::listening_about())
            .child(el().key("light").size(8.0, 8.0).radius(4.0).fill(theme::bad()))
            .child(line(text, SMALL, theme::ink()).key("text"))
    });
    row().center_y().gap(12.0).child(name).children(listens).child(el().key("space").grow(1.0))
}

/// Ends the page but leaves its window, to start it again.
fn stop_button(id: &str, open: &Open) -> Option<El> {
    let own = id.to_string();
    let running = matches!(open.session.state(), State::Starting | State::Running);
    running.then(|| {
        round_button("stop", icon(&icons::POWER_BUTTON, 15.0), t::plugins::stop(), move |app| {
            if let Some(open) = app.plugins.open.get(&own) {
                open.session.close();
            }
        })
    })
}

fn round_button(key: &'static str, glyph: El, label: &'static str, press: impl Fn(&mut Main) + 'static) -> El {
    el().key(key)
        .size(36.0, 36.0)
        .center()
        .radius(theme::RADIUS)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .hover_fill(theme::white(0.06))
        .on_press(move |app: &mut Main, _: &mut Tx| press(app))
        .child(glyph.color(theme::muted()))
}

pub fn content(id: &str, open: &Open, page: &mut Page) -> El {
    open.calm.set(page.calm);
    let body = match open.session.state() {
        State::Stopped(stop) => stopped(id, &stop, page),
        _ => match &open.page {
            Some(tree) => {
                // A script that animates may make its next picture.
                open.session.drawn();
                draw::page(id, open, tree, page)
            }
            None => col().center().min_h(120.0).child(widgets::busy(page.k, 32.0)),
        },
    };
    let toast = open.toast.as_ref().map(|(turn, message, tone)| {
        let text = styled(message, BODY, theme::ink()).key("text").max_w(page.window.0 - 120.0);
        let card = row()
            .key(format!("toast{turn}"))
            .px(16.0)
            .py(10.0)
            .radius(theme::CARD_RADIUS)
            .fill(theme::popup())
            .border(1.0, draw::tone(tone).alpha(0.6))
            .role("status")
            .child(text);
        row().key("toast").absolute(0.0, page.window.1 - 110.0).w(page.window.0).justify_center().child(card)
    });
    page.layer.extend(toast);
    if open.session.is_computing() {
        page.layer.push(computing(id, page));
    }
    let body = body.key("page");
    // A dialog can be as high as what is in it, and its page stretches into its
    // edges, which a width of its own would forbid.
    if open.form() == Form::Dialog { body } else { body.w_full().h_full() }
}

/// Until it is done its page doesn't answer.
fn computing(id: &str, page: &Page) -> El {
    let own = id.to_string();
    let stop = Action::new("stop", t::plugins::behind_stop(), move |app: &mut Main, _: &mut Tx| {
        if let Some(open) = app.plugins.open.get(&own) {
            open.session.close();
        }
    });
    let card = row()
        .key("card")
        .pl(16.0)
        .pr(8.0)
        .py(8.0)
        .gap(12.0)
        .center_y()
        .radius(theme::CARD_RADIUS)
        .fill(theme::popup())
        .border(1.0, theme::white(0.1))
        .role("status")
        .child(widgets::busy(page.k, 16.0))
        .child(styled(t::plugins::computing(), BODY, theme::ink()).key("text"))
        .child(stop.small().build(page.k));
    row().key("computing").absolute(0.0, page.window.1 - 60.0).w(page.window.0).justify_center().child(card)
}

fn stopped(id: &str, stop: &Stop, page: &Page) -> El {
    let (title, text) = match stop {
        Stop::Closed => (t::plugins::stopped(), String::new()),
        Stop::TooLong => (t::plugins::stopped(), t::plugins::too_long().into()),
        Stop::Stuck => (t::plugins::stopped(), t::plugins::stuck().into()),
        Stop::TooMuchMemory => (t::plugins::stopped(), t::plugins::much_memory().into()),
        Stop::Failed(error) => (t::plugins::failed(), error.clone()),
    };
    let own = id.to_string();
    let again = Action::new("again", t::plugins::restart(), move |app: &mut Main, tx: &mut Tx| {
        app.open_plugin(&own, tx);
    });
    col()
        .center()
        .gap(12.0)
        .child(icon(&icons::ERROR_BADGE, 40.0).color(theme::caution()))
        .child(styled(title, SUBTITLE, theme::ink()).key("title"))
        .children((!text.is_empty()).then(|| note(text).key("text").max_w(page.window.0 * 0.8).selectable(true)))
        .child(again.icon(&icons::REFRESH).build(page.k))
}

/// For pictures: starts it here and now, and waits for its first page.
pub fn show_now(app: &mut Main, id: &str) {
    let (Some(store), Some(package)) =
        (app.plugins.store.clone(), app.plugins.item(id).and_then(|item| item.package.clone()))
    else {
        return;
    };
    let Ok(session) = store.page(id, Arc::new(|| ())) else { return };
    session.focus(true);
    // Until it has been the same for a while: it may load first.
    let (mut page, mut same) = (None, 0);
    for _ in 0..500 {
        let now = session.page().map(|page| page.outline());
        same = if now == page { same + 1 } else { 0 };
        page = now;
        if (page.is_some() && same > 50) || matches!(session.state(), State::Stopped(_)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut open = Open::new(session, package, app.plugins.photos.page());
    open.refresh();
    if open.form() == Form::Window {
        app.plugins.shown = Some(id.into());
    } else {
        let form =
            app.plugins.item(id).and_then(|item| item.package.as_ref()).map(|package| package.manifest.view.kind);
        let way = if app.plugins.beside { Way::Navigation } else { Way::List };
        app.show_inside(id, form.unwrap_or_default(), way);
    }
    app.plugins.open.insert(id.into(), open);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_was_typed_since_is_untold() {
        let mut text = Text::default();
        text.give("a");
        assert!(!text.is_untold());
        text.edit.replace_text("ab");
        assert!(text.is_untold());
        text.tell();
        assert!(!text.is_untold());
        text.edit.replace_text("abc");
        text.give("ab");
        assert!(text.is_untold() && text.edit.text == "abc");
        text.tell();
        // The plugin empties it without an answer.
        text.give("");
        assert!(!text.is_untold() && text.edit.text.is_empty());
    }

    #[test]
    fn a_list_goes_where_it_is_told_once() {
        let list = |goal: Json| {
            let props = json!({ "count": 9, "heights": [10.0, 30.0], "scrollTo": goal });
            let props = Arc::new(props.as_object().unwrap().clone().into_iter().collect());
            let mut node = Node::default();
            (node.kind, node.props) = ("list".into(), props);
            node
        };
        let of = |goal| Goal::of(&list(goal));
        assert_eq!(of(json!(4)), Some(Goal { row: 4, top: false, turn: 0 }));
        let top = of(json!({ "row": 4, "align": "top" }));
        assert!(top.is_some_and(|goal| goal.top) && top != of(json!({ "row": 4, "align": "top", "turn": 1 })));
        assert!(of(json!({ "align": "top" })).is_none() && of(json!(null)).is_none());
        // The last height is that of all rows after it.
        let above = |row| super::super::draw::above(&list(json!(0)), row);
        assert_eq!([above(0), above(1), above(2), above(4), above(100)], [0.0, 10.0, 40.0, 100.0, 250.0]);
    }

    fn front(app: &Main) -> &str {
        app.plugin_in_front().map_or("", String::as_str)
    }

    #[test]
    fn a_dialog_leaves_the_page_below() {
        let mut app = Main { tab: Tab::Home, ..Main::default() };
        app.show_inside("dialog", Form::Dialog, Way::Navigation);
        assert!(app.tab == Tab::Home && front(&app) == "dialog");
        app.close_plugin("dialog");
        app.show_inside("page", Form::Full, Way::Navigation);
        assert!(app.tab == Tab::Pinned && front(&app) == "page");
        app.show_inside("dialog", Form::Dialog, Way::Navigation);
        assert!(app.tab == Tab::Pinned && front(&app) == "dialog");
        app.close_plugin("dialog");
        assert!(app.tab == Tab::Pinned && front(&app) == "page");
    }

    #[test]
    fn each_page_is_asked_about_and_updates_wait() {
        let mut app = Main::default();
        app.ask_unsaved("one", Leave::Update("a".into()));
        app.ask_unsaved("two", Leave::Close(None));
        app.ask_unsaved("two", Leave::TurnOff);
        let asked = |app: &Main| app.plugins.unsaved.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
        assert_eq!(asked(&app), ["two", "one"]);
        assert!(app.unsaved_at(Some("two")).is_none() && app.unsaved_at(None) == Some(0));
        app.stay(None);
        assert_eq!(asked(&app), ["one"]);
        app.stay(None);
        assert!(asked(&app).is_empty());
        // The installer isn't forgotten over something else about its page, and
        // doesn't take the place of what is being answered.
        app.ask_unsaved("one", Leave::Update("a".into()));
        app.ask_unsaved("one", Leave::Quit);
        app.ask_unsaved("one", Leave::Update("b".into()));
        let (first, last) = (&app.plugins.unsaved[0].1, &app.plugins.unsaved[1].1);
        assert!(matches!(first, Leave::Quit) && matches!(last, Leave::Update(path) if path.ends_with("b")));
        assert_eq!(app.plugins.unsaved.len(), 2);
    }

    #[test]
    fn a_page_left_behind_stays_there() {
        let mut app = Main::default();
        app.show_inside("page", Form::Full, Way::Navigation);
        app.open(Tab::Plugins);
        assert_eq!(front(&app), "");
        // Something else from the list, and then an update.
        app.show_inside("dialog", Form::Dialog, Way::List);
        app.show_inside("page", Form::Full, Way::Again);
        assert!(app.tab == Tab::Plugins && app.plugins.beside && front(&app) == "dialog");
        app.close_plugin("dialog");
        app.show_inside("page", Form::Full, Way::List);
        assert!(app.tab == Tab::Plugins && !app.plugins.beside && front(&app) == "page");
        // One that became a dialog with its update has only one place.
        app.show_inside("page", Form::Dialog, Way::Again);
        assert!(app.plugins.full.is_none() && front(&app) == "page");
    }
}
