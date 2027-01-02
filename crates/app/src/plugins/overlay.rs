//! Draws the plugins' overlays over the game: one transparent window for all of
//! them, which lets every click through and never takes the keyboard. It has a
//! [`Main`] of its own, so that plugins' pages are drawn and heard there as
//! everywhere, and the main window has no work with them.
//!
//! [`follow`] runs for as long as the program does, and sleeps while no overlay
//! is on. Without anything to show the window is hidden.

use super::Store;
use super::window::{Open, content};
use crate::state::{Handle, Main, Page};
use rune::{Cx, Display, El, el};
use sctoolbox_plugins::manifest::Form;
use sctoolbox_plugins::store::{Game, Overlay, Screen};
use sctoolbox_plugins::tree::Node;
use sctoolbox_plugins::{Session, State, Stop};
use sctoolbox_quick_input::game::{Area, Finder, GameWindow};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often the game's window is looked for.
const NEAR: Duration = Duration::from_millis(100);
const FAR: Duration = Duration::from_millis(700);
/// For what goes away slowly, after the last of it left the page.
const LINGER: Duration = Duration::from_secs(1);
/// The screens are asked for again after this.
const LOOK: Duration = Duration::from_secs(2);
/// Without the game's window a preview has at most this much, in points.
const PREVIEW: (f32, f32) = (1280.0, 720.0);

/// What [`view`] draws of the open pages.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    plugins: BTreeSet<String>,
    /// Shows where the edges are, for a preview without the game.
    outline: bool,
}

#[derive(Default)]
struct Signal {
    poked: Mutex<bool>,
    bell: Condvar,
}

static SIGNAL: Signal = Signal { poked: Mutex::new(false), bell: Condvar::new() };

/// Something changed that [`follow`] should know at once.
pub fn poke() {
    *lock(&SIGNAL.poked) = true;
    SIGNAL.bell.notify_all();
}

fn wait(most: Option<Duration>) {
    let poked = lock(&SIGNAL.poked);
    let quiet = |poked: &mut bool| !*poked;
    *match most {
        Some(most) => SIGNAL.bell.wait_timeout_while(poked, most, quiet).unwrap_or_else(PoisonError::into_inner).0,
        None => SIGNAL.bell.wait_while(poked, quiet).unwrap_or_else(PoisonError::into_inner),
    } = false;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The window, and what shows and moves it.
#[derive(Clone)]
pub struct Surface {
    pub handle: Handle,
    #[cfg(not(target_os = "linux"))]
    window: rune::WindowHandle,
    #[cfg(target_os = "linux")]
    window: rune::OverlayHandle<Main>,
}

/// Recording programs choose windows by their title.
#[cfg(not(target_os = "linux"))]
const TITLE: &str = "SCToolBox - Overlay";

/// An ordinary window, which recording programs find: they leave out tool
/// windows.
#[cfg(not(target_os = "linux"))]
pub fn add(app: &mut rune::App<Main>) -> Surface {
    use sctoolbox_ui::{TEXT, frame};
    let spec = rune::AppSpec { min_size: None, ..frame::spec(TITLE, Main::default, view) };
    let own = rune::App::new_with(spec, Main::default)
        .font_smoothing(TEXT)
        .text_tuning(frame::tuning())
        .windows_window(
            rune::WindowsWindowOptions::default().no_activate(true).skip_taskbar(true).undecorated_shadow(false),
        )
        .windowless();
    let mut options = rune::WindowOptions::default();
    (options.transparent, options.borderless) = (true, true);
    (options.click_through, options.always_on_top) = (true, true);
    (options.visible, options.resizable) = (false, false);
    let (handle, window) = app.window(rune::WindowSpec::from_app("overlay", own).options(options));
    Surface { handle: Handle::App(handle), window }
}

/// On Wayland a layer over all windows, on X11 a window that its manager leaves
/// alone.
#[cfg(target_os = "linux")]
pub fn add(app: &mut rune::App<Main>) -> Surface {
    let options = rune::OverlayOptions {
        keys: rune::KeyPolicy::None,
        input: rune::OverlayInput::None,
        ..rune::OverlayOptions::default()
    };
    let spec = rune::OverlaySpec::new("overlay", PREVIEW, view).options(options).release_gpu_when_hidden();
    let window = app.overlay(spec, Main::default());
    Surface { handle: Handle::Over(window.clone()), window }
}

/// Where it is, once it is there.
#[derive(Clone, Debug, Default, PartialEq)]
struct Placed {
    size: (f32, f32),
    problem: Option<String>,
}

impl Surface {
    /// On the window's thread: over `area`, or in the middle of the first
    /// screen.
    fn place(&self, game: Option<&GameWindow>) -> Placed {
        let Some((display, [x, y, width, height])) = spot(&rune::displays(), game) else { return Placed::default() };
        #[cfg(target_os = "linux")]
        {
            if let Some(id) = display.id {
                self.window.set_display(rune::DisplayTarget::Id(id));
            }
            self.window.set_placement(Some(rune::OverlayPlacement::Rect { x, y, width, height }));
            Placed { size: (width, height), problem: self.window.failure() }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let pixels = |at: f32, screen: i32| screen + (f64::from(at) * display.scale).round() as i32;
            let corner = (pixels(x, display.position.0), pixels(y, display.position.1));
            let size = (pixels(width, 0) as u32, pixels(height, 0) as u32);
            let now = self.window.placement();
            if now.is_none_or(|now| now.content_position != corner || now.content_size != size) {
                // It counts with the scale of the screen it is on, which is
                // another one until it has moved: then the next look is right.
                let scale = self.window.scale().unwrap_or(display.scale);
                let points = |pixels: u32| (f64::from(pixels) / scale) as f32;
                let corner = (f64::from(corner.0) / scale, f64::from(corner.1) / scale);
                self.window.set_outer_frame(corner, (points(size.0), points(size.1)));
            }
            Placed { size: (width, height), problem: self.window.failure() }
        }
    }
}

/// The screen and the place on it, in its points.
fn spot(displays: &[Display], game: Option<&GameWindow>) -> Option<(Display, [f32; 4])> {
    let points = |display: &Display| {
        let side = |pixels: u32| (f64::from(pixels) / display.scale) as f32;
        (side(display.size.0), side(display.size.1))
    };
    let Some(game) = game else {
        let display = displays.iter().find(|display| display.primary).or(displays.first())?;
        let (width, height) = points(display);
        let share = (width * 0.8 / PREVIEW.0).min(height * 0.8 / PREVIEW.1).min(1.0);
        let (w, h) = ((PREVIEW.0 * share).round(), (PREVIEW.1 * share).round());
        return Some((display.clone(), [((width - w) / 2.0).round(), ((height - h) / 2.0).round(), w, h]));
    };
    let bounds = |display: &Display| Area {
        x: display.position.0,
        y: display.position.1,
        width: display.size.0 as i32,
        height: display.size.1 as i32,
    };
    let (display, on) = match &game.monitor {
        // Its pixels are not ours, only the share of the screen is the same.
        Some((name, place)) => {
            let named = displays.iter().find(|display| display.name.as_deref() == Some(name));
            (named.or(displays.iter().find(|display| bounds(display) == *place)).or(displays.first())?, *place)
        }
        None => {
            let display = displays.iter().max_by_key(|display| bounds(display).shared(game.area))?;
            (display, bounds(display))
        }
    };
    let (width, height) = points(display);
    let part = |pixels: i32, of: i32, points: f32| (f64::from(pixels) / f64::from(of.max(1))) as f32 * points;
    let area = game.area;
    let (x, y) = (part(area.x - on.x, on.width, width), part(area.y - on.y, on.height, height));
    Some((display.clone(), [x, y, part(area.width, on.width, width), part(area.height, on.height, height)]))
}

/// Keeps the overlays going, for as long as the program runs.
pub fn follow(surface: Surface, store: Store) {
    let run = move || {
        let mut follower = Follower::new(surface, store);
        loop {
            wait(follower.turn());
        }
    };
    if let Err(error) = std::thread::Builder::new().name("overlays".into()).spawn(run) {
        tracing::error!(%error, "no overlays");
    }
}

struct Follower {
    surface: Surface,
    store: Store,
    /// Only for what a page's session is started with.
    own: Main,
    finder: Finder,
    sessions: HashMap<String, Arc<Session>>,
    seen: Seen,
    /// Of which the window was told last, and when.
    at: Option<(Option<GameWindow>, Instant)>,
    placed: Arc<Mutex<Placed>>,
    shown: bool,
    /// When something was last to be seen.
    filled: Option<Instant>,
}

impl Follower {
    fn new(surface: Surface, store: Store) -> Self {
        let mut own = Main { handle: Some(surface.handle.clone()), ..Main::default() };
        own.plugins.store = Some(store.clone());
        let with = store.clone();
        surface.handle.update(move |app, _| app.plugins.store = Some(with));
        Self {
            surface,
            store,
            own,
            finder: Default::default(),
            sessions: HashMap::new(),
            seen: Seen::default(),
            at: None,
            placed: Arc::default(),
            shown: false,
            filled: None,
        }
    }

    /// One look at everything; how long until the next, at most.
    fn turn(&mut self) -> Option<Duration> {
        let wanted = self.store.overlays();
        self.start_and_stop(&wanted);
        if wanted.is_empty() {
            self.show(false);
            (self.at, self.filled) = (None, None);
            self.store.set_screen(Screen::default());
            return None;
        }
        let game = self.finder.find();
        let front = game.as_ref().is_some_and(|game| game.front);
        let previews = wanted.iter().any(|overlay| overlay.preview);
        self.place(game.as_ref(), previews);
        let here = || wanted.iter().filter(|overlay| front || overlay.preview);
        let seen = Seen {
            plugins: here().map(|overlay| overlay.plugin.clone()).collect(),
            outline: previews && game.is_none(),
        };
        if self.seen != seen {
            self.seen = seen.clone();
            self.surface.handle.update(move |app, _| app.plugins.seen = seen);
        }
        let filled = |overlay: &&Overlay| {
            let session = self.sessions.get(&overlay.plugin);
            session.is_some_and(|session| session.page().is_some_and(|page| is_filled(&page, session)))
        };
        let filled = previews || here().any(|overlay| filled(&overlay));
        if filled {
            self.filled = Some(Instant::now());
        }
        let lingers = self.filled.is_some_and(|last| last.elapsed() < LINGER);
        let recorded = wanted.iter().any(|overlay| overlay.recordable) && front;
        let opaque = (front || previews) && !self.finder.blends();
        let may = (front || previews) && !opaque;
        self.show(may && (filled || lingers || recorded));
        let Placed { size, problem } = lock(&self.placed).clone();
        let problem = problem.or(opaque.then(|| t::plugins::overlay_opaque().to_string()));
        let state = match &game {
            None => Game::None,
            Some(game) if game.front => Game::Front,
            Some(_) => Game::Behind,
        };
        self.store.set_screen(Screen { game: state, size, shown: may && problem.is_none(), problem });
        Some(if front || previews { NEAR } else { FAR })
    }

    fn start_and_stop(&mut self, wanted: &[Overlay]) {
        let gone = |id: &String| !wanted.iter().any(|overlay| overlay.plugin == *id);
        for id in self.sessions.keys().filter(|id| gone(id)).cloned().collect::<Vec<_>>() {
            self.end(&id);
        }
        for Overlay { plugin: id, .. } in wanted {
            let stopped = self.sessions.get(id).and_then(|session| match session.state() {
                State::Stopped(stop) => Some(stop),
                _ => None,
            });
            match stopped {
                // Its package changed, or the user started it anew.
                Some(Stop::Closed) => self.end(id),
                Some(Stop::Failed(error)) => self.fail(id, error),
                Some(Stop::TooMuchMemory) => self.fail(id, "too much memory".into()),
                Some(Stop::TooLong | Stop::Stuck) => self.fail(id, "no answer".into()),
                None => {}
            }
            if !self.sessions.contains_key(id) && !self.start(id) {
                continue;
            }
        }
    }

    fn start(&mut self, id: &str) -> bool {
        let package = self.store.list().into_iter().find(|item| item.id == id).and_then(|item| item.package);
        let (Some(package), Some(wake)) = (package, self.own.wake(id)) else { return false };
        let wake = Arc::new(move || {
            wake();
            poke();
        });
        let session = match self.store.overlay(id, wake) {
            Ok(session) => session,
            Err(error) => {
                self.fail(id, error);
                return false;
            }
        };
        self.sessions.insert(id.into(), session.clone());
        // Its page gets all the room there is, whatever form the plugin's own
        // page has.
        let mut package = (*package).clone();
        package.manifest.view.kind = Form::Full;
        let id = id.to_string();
        self.surface.handle.update(move |app, _| {
            let mut open = Open::new(session, Arc::new(package), app.plugins.photos.page());
            open.refresh();
            app.plugins.open.insert(id.clone(), open);
            app.plugin_pictures(&id);
            app.plugin_photos(&id);
            app.plugin_readers(&id);
        });
        true
    }

    fn end(&mut self, id: &str) {
        if let Some(session) = self.sessions.remove(id) {
            session.close();
        }
        let id = id.to_string();
        self.surface.handle.update(move |app, _| drop(app.plugins.open.remove(&id)));
    }

    fn fail(&mut self, id: &str, why: String) {
        self.end(id);
        self.store.overlay_failed(id, why);
    }

    fn place(&mut self, game: Option<&GameWindow>, previews: bool) {
        if game.is_none() && !previews {
            self.at = None;
            return;
        }
        // Not what is in front: that changes nothing about the place.
        let game = game.map(|game| GameWindow { front: true, ..game.clone() });
        if self.at.as_ref().is_some_and(|(at, when)| *at == game && when.elapsed() < LOOK) {
            return;
        }
        self.at = Some((game.clone(), Instant::now()));
        let (surface, placed) = (self.surface.clone(), self.placed.clone());
        self.surface.handle.update_quietly(move || {
            let now = surface.place(game.as_ref());
            if std::mem::replace(&mut *lock(&placed), now.clone()) != now {
                poke();
            }
        });
    }

    fn show(&mut self, shown: bool) {
        if std::mem::replace(&mut self.shown, shown) != shown {
            if shown { self.surface.window.show() } else { self.surface.window.hide() }
        }
    }
}

/// Whether there is anything to see of it.
fn is_filled(node: &Node, session: &Session) -> bool {
    let style = node.style.as_deref();
    if style.is_some_and(|style| style.opacity == Some(0.0) && style.repeat.is_none()) {
        return false;
    }
    let painted = style.is_some_and(|style| {
        let framed = style.border_width.is_some_and(|sides| sides.iter().any(|side| *side > 0.0));
        framed
            || [&style.background.is_some(), &style.shadow.is_some(), &style.backdrop_blur.is_some()].contains(&&true)
    });
    let own = match node.kind.as_str() {
        "page" | "view" | "column" | "row" | "grid" => !matches!(node.text("fill"), "" | "none"),
        "spacer" => false,
        "text" => !node.text("value").is_empty(),
        "canvas" => session.picture(node.text("canvas")).is_none_or(|picture| !picture.items.is_empty()),
        _ => true,
    };
    own || painted || node.children.iter().any(|child| is_filled(child, session))
}

fn view(app: &Main, cx: &mut Cx<Main>) -> El {
    let (width, height) = cx.window_size();
    let now = cx.unix_ms();
    let whole = |part: El| part.absolute(0.0, 0.0).w(width).h(height);
    let pages = app.plugins.seen.plugins.iter().filter_map(|id| {
        let open = app.plugins.open.get(id)?;
        let runs = matches!(open.session.state(), State::Running) && open.page.is_some();
        // Nothing could be pressed in a menu or a dialog here.
        let mut page =
            Page { k: theme::kit(), layer: Vec::new(), window: (width, height), now, wake: None, calm: false };
        runs.then(|| whole(content(id, open, &mut page)).key(format!("overlay-{id}")))
    });
    let outline = app.plugins.seen.outline.then(|| whole(el()).key("outline").border(1.0, theme::white(0.5)));
    el().w(width).h(height).children(pages).children(outline)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(name: &str, position: (i32, i32), size: (u32, u32), scale: f64, primary: bool) -> Display {
        Display { id: None, name: Some(name.into()), position, size, scale, primary }
    }

    fn game(x: i32, y: i32, width: i32, height: i32, monitor: Option<(&str, Area)>) -> GameWindow {
        let monitor = monitor.map(|(name, place)| (name.to_string(), place));
        GameWindow { area: Area { x, y, width, height }, front: true, monitor }
    }

    #[test]
    fn lies_exactly_over_the_game() {
        let screens =
            [display("left", (-1920, 0), (1920, 1080), 1.0, false), display("main", (0, 0), (3840, 2160), 1.5, true)];
        let at = |game: Option<&GameWindow>| {
            let (display, place) = spot(&screens, game).unwrap();
            (display.name.unwrap(), place)
        };
        // In the middle of the first screen without it.
        assert_eq!(at(None), ("main".into(), [640.0, 360.0, 1280.0, 720.0]));
        let whole = game(0, 0, 3840, 2160, None);
        assert_eq!(at(Some(&whole)), ("main".into(), [0.0, 0.0, 2560.0, 1440.0]));
        let window = game(-1900, 40, 1600, 900, None);
        assert_eq!(at(Some(&window)), ("left".into(), [20.0, 40.0, 1600.0, 900.0]));
        // Xwayland counts in pixels of its own.
        let place = Area { x: 1280, y: 0, width: 2560, height: 1440 };
        let half = game(1280 + 1280, 0, 1280, 1440, Some(("main", place)));
        assert_eq!(at(Some(&half)), ("main".into(), [1280.0, 0.0, 1280.0, 1440.0]));
        assert!(spot(&[], None).is_none());
    }
}
