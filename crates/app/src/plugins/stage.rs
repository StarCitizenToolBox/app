//! `<model>`: a 3D model a native module made or the plugin brought, to be turned, moved and looked
//! at from near. It is drawn on a thread of its own, and only when it would
//! look different; while it moves plainer than when it has come to rest.

use super::draw::Draw;
use super::photos::Job;
use crate::state::Main;
use rune::native_surface::{ByteFrame, ColorInfo, Format, PlaneRecycler};
use rune::{
    Color, Cursor, Drag, El, Key, KeyEvent, NativeSurface, PointerButton, SurfaceFit, Tx, WheelEvent, col, el, row,
};
use rune_kit::IconButtonVariant;
use sctoolbox_model::{Model, Picture, Stop, View};
use sctoolbox_plugins::kept::Content;
use sctoolbox_plugins::tree::Node;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, SMALL};
use sctoolbox_ui::widgets::{self, icon_button, line};
use serde_json::json;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Behind a model.
const BACKGROUND: [u8; 3] = [36, 43, 50];
/// How far a drag over the whole height turns it.
const TURN: f32 = 4.0;
/// A step of the arrow keys, in radians, and one of the wheel.
const STEP: f32 = 0.15;
const ZOOM: f32 = 1.12;
/// It rests when nothing has moved for this long.
const REST: Duration = Duration::from_millis(140);
/// A picture of a moving model that takes longer gets fewer pixels.
const SLOW: Duration = Duration::from_millis(28);
const QUICK: Duration = Duration::from_millis(14);
/// Of its height and width at least.
const COARSEST: f32 = 0.5;
/// Without this much room there is no hint.
const ROOMY: (f32, f32) = (420.0, 240.0);
/// Of all models a page brought.
const MOST_BYTES: usize = 256 << 20;
/// One is read at a time: that takes more memory than it keeps.
static READS: Mutex<()> = Mutex::new(());

#[derive(Default)]
pub struct Stage {
    given: Given,
    painter: Option<Painter>,
    /// What is said in its place.
    missing: Option<&'static str>,
    /// It is being read.
    waits: bool,
    /// Nobody wants it any more.
    gone: Gone,
    takes: Option<Takes>,
}

/// What the page said last.
#[derive(Clone, Default, PartialEq)]
enum Given {
    #[default]
    Nothing,
    /// A module keeps it.
    Kept(String),
    Asset(String),
}

#[derive(Default)]
struct Gone(Arc<AtomicBool>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

/// So much of a page's room for models.
struct Takes(Arc<AtomicUsize>, usize);

impl Takes {
    fn new(room: Arc<AtomicUsize>, bytes: usize) -> Self {
        room.fetch_add(bytes, Relaxed);
        Self(room, bytes)
    }
}

impl Drop for Takes {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Relaxed);
    }
}

/// A model and what it takes of the page's room, or why there is none: for the
/// page, and for the user.
type Shown = Result<(Option<Takes>, Arc<Model>), (String, &'static str)>;

/// In words for who wrote the page.
fn reason(stop: Stop) -> String {
    match stop {
        Stop::Cancelled => "cancelled".into(),
        Stop::TooLarge(bytes) => {
            let (needs, most) = (bytes.div_ceil(1 << 20), MOST_BYTES >> 20);
            format!("it needs {needs} MB of memory; all models of a page together may have {most} MB")
        }
        Stop::Empty => "there is nothing to see in it".into(),
        Stop::Failed(error) => format!("{error:#}"),
    }
}

/// The thread that draws. It ends when this is dropped, and frees the model.
struct Painter {
    model: Arc<Model>,
    surface: NativeSurface,
    desk: Arc<Desk>,
}

#[derive(Default)]
struct Desk {
    order: Mutex<Order>,
    changed: Condvar,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Order {
    /// Until the user moves it, all of the model.
    view: Option<View>,
    /// In pixels; nothing is drawn before it is known.
    size: (u32, u32),
    /// It is being moved, and will be again in a moment.
    moving: bool,
    closed: bool,
}

/// Used again for the next picture: one is eight megabytes and more.
#[derive(Default)]
struct Sheets(Mutex<Vec<Vec<u8>>>);

impl PlaneRecycler for Sheets {
    fn recycle(&self, [sheet, _]: [Vec<u8>; 2]) {
        let mut sheets = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // One in sight and one being drawn.
        if sheets.len() < 2 {
            sheets.push(sheet);
        }
    }
}

impl Desk {
    fn order(&self) -> MutexGuard<'_, Order> {
        self.order.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Order)) {
        change(&mut self.order());
        self.changed.notify_all();
    }

    /// The next thing to draw, once it differs from what was drawn.
    fn next(&self, drawn: &Order) -> Order {
        let mut order = self.order();
        loop {
            if order.closed {
                return *order;
            }
            if *order == *drawn || order.size.0 == 0 || order.size.1 == 0 {
                order = self.changed.wait(order).unwrap_or_else(PoisonError::into_inner);
            } else {
                return *order;
            }
        }
    }

    /// Waits until nothing has changed for a while; then it is at rest.
    fn rest(&self, drawn: &Order) {
        let order = self.order();
        let same = |order: &mut Order| order == drawn;
        let (mut order, waited) =
            self.changed.wait_timeout_while(order, REST, same).unwrap_or_else(PoisonError::into_inner);
        if waited.timed_out() {
            order.moving = false;
        }
    }
}

/// Which share of its pixels a moving model gets next, of how long the last
/// picture took.
fn coarser(share: f32, took: Duration) -> f32 {
    if took > SLOW {
        (share * 0.8).max(COARSEST)
    } else if took < QUICK {
        (share * 1.15).min(1.0)
    } else {
        share
    }
}

fn paint(model: &Model, desk: &Desk, surface: &NativeSurface) {
    let sheets = Arc::new(Sheets::default());
    let (mut drawn, mut share, mut number) = (Order::default(), 1.0, 0);
    loop {
        let order = desk.next(&drawn);
        if order.closed {
            return;
        }
        let part = |pixels: u32| if order.moving { ((pixels as f32 * share) as u32).max(1) } else { pixels };
        let (width, height) = (part(order.size.0), part(order.size.1));
        let picture = Picture { width, height, smooth: !order.moving, background: BACKGROUND };
        let mut sheet = sheets.0.lock().unwrap_or_else(PoisonError::into_inner).pop().unwrap_or_default();
        let start = Instant::now();
        let view = order.view.unwrap_or_else(|| model.whole(width, height));
        model.draw(&view, &picture, &mut sheet);
        let took = start.elapsed();
        number += 1;
        let frame =
            ByteFrame { width, height, format: Format::Rgbx, color: ColorInfo::default(), planes: [sheet, Vec::new()] };
        if let Err(error) = surface.push_bytes_with_recycler(frame, number, sheets.clone()) {
            tracing::warn!("a model isn't shown: {error}");
        }
        tracing::trace!("model {width}x{height} {}: {took:?}", if order.moving { "moving" } else { "at rest" });
        drawn = order;
        if order.moving {
            share = coarser(share, took);
            desk.rest(&drawn);
        }
    }
}

impl Painter {
    fn new(model: Arc<Model>) -> std::io::Result<Self> {
        let (surface, desk) = (NativeSurface::new(), Arc::new(Desk::default()));
        let (own, shown, orders) = (model.clone(), surface.clone(), desk.clone());
        std::thread::Builder::new().name("model view".into()).spawn(move || paint(&own, &orders, &shown))?;
        Ok(Self { model, surface, desk })
    }

    fn look(&self, change: impl FnOnce(&mut View)) {
        self.desk.change(|order| {
            let before = order.view.unwrap_or_else(|| self.model.whole(order.size.0, order.size.1));
            let mut view = before;
            change(&mut view);
            if view != before {
                (order.view, order.moving) = (Some(view), true);
            }
        });
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        self.desk.change(|order| order.closed = true);
    }
}

impl Stage {
    /// Takes over what the page says now. Whether there is a model to fetch.
    pub fn give(&mut self, node: &Node) -> bool {
        let given = match (node.text("asset"), node.text("source")) {
            ("", "") => Given::Nothing,
            ("", source) => Given::Kept(source.into()),
            (asset, _) => Given::Asset(asset.into()),
        };
        if self.given == given {
            return false;
        }
        *self = Self { given, ..Self::default() };
        self.given != Given::Nothing
    }
}

fn painter_of<'a>(app: &'a Main, id: &str, key: &str) -> Option<&'a Painter> {
    app.plugins.open.get(id)?.stages.get(key)?.painter.as_ref()
}

impl Main {
    /// Shows the models the page asked for.
    pub fn plugin_stages(&mut self, id: &str) {
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        let mut shown = Vec::new();
        for key in std::mem::take(&mut open.unstaged) {
            let Some(stage) = open.stages.get_mut(&key) else { continue };
            let source = match stage.given.clone() {
                Given::Nothing => continue,
                Given::Kept(source) => source,
                Given::Asset(asset) => {
                    let Some(handle) = self.handle.clone() else { continue };
                    stage.waits = true;
                    let (gone, room, package) =
                        (stage.gone.0.clone(), open.room_of_models.clone(), open.package.clone());
                    let (id, job) = (id.to_string(), Job::new(&self.jobs));
                    std::thread::spawn(move || {
                        let made = {
                            let _one = READS.lock().unwrap_or_else(PoisonError::into_inner);
                            if gone.load(Relaxed) {
                                return;
                            }
                            let read = || {
                                let glb = package.asset(&asset).map_err(|error| format!("assets/{asset}: {error}"))?;
                                let most = MOST_BYTES.saturating_sub(room.load(Relaxed));
                                Model::of_own(&glb, most, &|_| !gone.load(Relaxed)).map_err(reason)
                            };
                            // What breaks the reader is a broken file.
                            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
                            let made = made.unwrap_or_else(|_| Err("it can't be read".into()));
                            made.map(|model| (Takes::new(room.clone(), model.bytes()), Arc::new(model)))
                        };
                        handle.update(move |app: &mut Main, _| {
                            if !gone.load(Relaxed) {
                                app.stage_ready(&id, &key, made);
                            }
                            drop(job);
                        });
                    });
                    continue;
                }
            };
            let model = match open.session.kept(&source) {
                Some(Content::Model(model)) => Ok((None, model)),
                _ => Err((format!("there is no model {source}"), t::model::missing())),
            };
            shown.push((key, model));
        }
        for (key, model) in shown {
            self.stage_shows(id, &key, model);
        }
    }

    fn stage_ready(&mut self, id: &str, key: &str, made: Result<(Takes, Arc<Model>), String>) {
        let model = made.map(|(takes, model)| (Some(takes), model)).map_err(|error| (error, t::model::broken()));
        self.stage_shows(id, key, model);
    }

    fn stage_shows(&mut self, id: &str, key: &str, model: Shown) {
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        let Some(stage) = open.stages.get_mut(key) else { return };
        stage.waits = false;
        let painter = model.and_then(|(takes, model)| {
            stage.takes = takes;
            Painter::new(model).map_err(|error| (error.to_string(), t::model::broken()))
        });
        match painter {
            Ok(painter) => stage.painter = Some(painter),
            Err((error, words)) => {
                stage.missing = Some(words);
                open.session.warn(format!("<model> {key}: {error}"));
                let node = |node: &Node| node.kind == "model" && node.text("key") == key;
                let node = open.page.as_ref().and_then(|page| page.find(&node));
                if let Some(handler) = node.and_then(|node| node.handler("onError")) {
                    open.session.happened(handler, json!({ "type": "error", "message": error }));
                }
            }
        }
    }
}

impl Draw<'_> {
    pub fn stage(&self, node: &Node) -> El {
        let key: Rc<str> = node.text("key").into();
        let [r, g, b] = BACKGROUND;
        let frame = el().w_full().h_full().min_w(0.0).min_h(0.0).clip_rounded(theme::CARD_RADIUS);
        let frame = frame.fill(Color::srgb_u8(r, g, b)).border(1.0, theme::white(0.07));
        let Some(stage) = self.open.stages.get(&*key) else { return frame };
        let Some(painter) = &stage.painter else {
            let words = stage.missing.map(|words| line(words, SMALL, theme::muted()));
            let words = words.or_else(|| stage.waits.then(|| widgets::busy(self.k, 28.0)));
            return frame.child(col().w_full().h_full().center().children(words));
        };
        let (place, id, own) = (format!("model {key}"), self.id.clone(), key.clone());
        let size = self.open.sizes.get(&place).copied();
        let frame = frame.on_layout_tx(move |app: &mut Main, [_, _, width, height]: [f32; 4], tx: &mut Tx| {
            let pixels = |points: f32| (points * tx.scale()).round().clamp(0.0, 8192.0) as u32;
            if let Some(painter) = painter_of(app, &id, &own) {
                painter.desk.change(|order| order.size = (pixels(width), pixels(height)));
            }
            let known =
                app.plugins.open.get_mut(&*id).and_then(|open| open.sizes.insert(place.clone(), (width, height)));
            if known == Some((width, height)) {
                tx.live_only();
            }
        });
        let roomy = size.is_some_and(|(width, height)| width >= ROOMY.0 && height >= ROOMY.1);
        let hint = roomy.then(|| {
            let words = line(t::model::hint(), SMALL, theme::white(0.5));
            row().key("hint").pin(Some(14.0), None, None, Some(12.0)).inert().child(words)
        });
        let (id, own) = (self.id.clone(), key.clone());
        let reset = icon_button(
            self.k,
            "reset",
            &icons::RESET,
            t::model::reset(),
            IconButtonVariant::Ghost,
            move |app: &mut Main, _| {
                if let Some(painter) = painter_of(app, &id, &own) {
                    painter.desk.change(|order| order.view = None);
                }
            },
        );
        let reset = row().key("corner").pin(None, None, Some(6.0), Some(6.0)).child(reset);
        frame.child(self.sight(&key, painter)).children(hint).child(reset)
    }

    /// The model itself: drag to turn it, with the right button or Shift to
    /// move it; the wheel goes nearer.
    fn sight(&self, key: &Rc<str>, painter: &Painter) -> El {
        let (id, own) = (self.id.clone(), key.clone());
        let drag = move |app: &mut Main, drag: &mut Drag, tx: &mut Tx| {
            tx.live_only();
            // How far it was the time before.
            let way = [drag.dx - drag.data_xy[0], drag.dy - drag.data_xy[1]].map(|way| way / drag.h.max(1.0));
            drag.data_xy = [drag.dx, drag.dy];
            let moves = tx.button() != PointerButton::Primary || tx.mods().shift;
            if let Some(painter) = painter_of(app, &id, &own) {
                painter.look(|view| if moves { view.pan(way.into()) } else { view.turn(way[0] * TURN, way[1] * TURN) });
            }
        };
        let (id, own) = (self.id.clone(), key.clone());
        let wheel = move |app: &mut Main, wheel: WheelEvent, tx: &mut Tx| {
            tx.live_only();
            if let Some(painter) = painter_of(app, &id, &own) {
                // A notch of a mouse is some fifty points.
                painter.look(|view| view.zoom(ZOOM.powf((-wheel.dy / 50.0).clamp(-3.0, 3.0))));
            }
            true
        };
        let (id, own) = (self.id.clone(), key.clone());
        let keys = move |app: &mut Main, event: &KeyEvent, tx: &mut Tx| {
            let change: fn(&mut View) = match &event.key {
                Key::Left => |view| view.turn(-STEP, 0.0),
                Key::Right => |view| view.turn(STEP, 0.0),
                Key::Up => |view| view.turn(0.0, -STEP),
                Key::Down => |view| view.turn(0.0, STEP),
                Key::Text(key) if matches!(key.as_str(), "+" | "=") => |view| view.zoom(1.0 / ZOOM),
                Key::Text(key) if key.as_str() == "-" => |view| view.zoom(ZOOM),
                Key::Home => |_| (),
                _ => return false,
            };
            tx.live_only();
            let Some(painter) = painter_of(app, &id, &own) else { return false };
            if event.key == Key::Home {
                painter.desk.change(|order| order.view = None);
            } else {
                painter.look(change);
            }
            true
        };
        let all = [PointerButton::Primary, PointerButton::Secondary, PointerButton::Middle];
        let picture = el().w_full().h_full().native_surface(&painter.surface, SurfaceFit::Fill);
        let sight =
            el().key("sight").w_full().h_full().role("img").label(t::model::label()).focusable(true).on_key(keys);
        sight.cursor(Cursor::Grab).pointer_buttons(all).on_drag(drag).on_wheel(wheel).child(picture)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Ends the test, and not the computer, when something waits forever.
    fn soon(done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "it never came");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn draws_when_something_changed_and_then_rests() {
        let desk = Arc::new(Desk::default());
        let first = Order { size: (40, 30), ..Order::default() };
        // Without a size there is nothing to do.
        let asked = desk.clone();
        let waits = std::thread::spawn(move || asked.next(&Order::default()));
        desk.change(|order| order.view = Some(View::default()));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waits.is_finished());
        desk.change(|order| *order = first);
        assert!(waits.join().unwrap() == first);

        desk.change(|order| order.moving = true);
        let moving = desk.next(&first);
        assert!(moving.moving);
        desk.rest(&moving);
        let still = desk.next(&moving);
        assert!(still == first);
        let asked = desk.clone();
        let idle = std::thread::spawn(move || asked.next(&still).closed);
        std::thread::sleep(REST * 2);
        assert!(!idle.is_finished());
        desk.change(|order| order.closed = true);
        assert!(idle.join().unwrap());
    }

    #[test]
    fn a_closed_view_frees_its_model() {
        let model = Arc::new(Model::default());
        let painter = Painter::new(model.clone()).unwrap();
        painter.desk.change(|order| order.size = (64, 48));
        painter.look(|view| view.turn(1.0, 0.0));
        assert!(Arc::strong_count(&model) == 3 && painter.desk.order().moving);
        drop(painter);
        soon(|| Arc::strong_count(&model) == 1);
    }

    #[test]
    fn slow_pictures_get_fewer_pixels_and_quick_ones_all() {
        let slow = (0..9).fold(1.0, |share, _| coarser(share, SLOW * 2));
        assert_eq!(slow, COARSEST);
        assert_eq!(coarser(slow, SLOW - QUICK / 2), COARSEST);
        assert_eq!((0..9).fold(slow, |share, _| coarser(share, QUICK / 2)), 1.0);
    }
}
