//! `<audio>`: a sound a native module made, with its outline, its controls and
//! the time. All of it is the app's; the page hears when the sound has ended.
//! One plays at a time, whichever page it is on.

use super::draw::{Draw, disabled};
use super::voice::{LOUDEST, Now, Voice};
use crate::state::Main;
use rune::{Color, Drag, El, Key, KeyEvent, LiveRev, LiveText, Phase, Shape, Tx, canvas_with_live, col, el, row};
use rune_kit::{IconButtonVariant, Slider};
use sctoolbox_core::sound::Pcm;
use sctoolbox_plugins::kept::Content;
use sctoolbox_plugins::tree::Node;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, SMALL};
use sctoolbox_ui::widgets::{icon_button, line};
use sctoolbox_ui::{icons, widgets};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

const HEIGHT: f32 = 72.0;
/// A narrower one has no slider for the volume, only the button.
const ROOMY: f32 = 500.0;
const BAR: f32 = 3.0;
const GAP: f32 = 2.0;
/// How often the outline is drawn while it grows.
const FILLS: Duration = Duration::from_millis(33);
/// What the arrow keys go by.
const STEP: f64 = 5.0;

#[derive(Default)]
pub struct Tune {
    /// What the page said last.
    given: String,
    plays_itself: bool,
    sound: Sound,
    /// Where it is while it is silent.
    at: u64,
    voice: Option<Voice>,
    /// It plays, or is about to.
    playing: bool,
    /// Counts what was started: what comes from before is nothing now.
    turn: u64,
    cancel: Arc<AtomicBool>,
    /// The sound card is gone, or there is none.
    silent: bool,
    /// That of the app, for the drawing.
    level: Level,
}

#[derive(Default)]
enum Sound {
    #[default]
    None,
    /// It is being opened.
    Waits,
    /// It can't be.
    Broken,
    Ready(Arc<Ready>),
}

struct Ready {
    /// The rest of it may still be decoded.
    pcm: Arc<Pcm>,
    spot: Spot,
}

/// Where the sound is, as seen: it moves without the page being drawn again.
struct Spot {
    frame: AtomicU64,
    /// The pointer has it.
    held: AtomicBool,
    moved: LiveRev,
    clock: LiveText,
}

/// How loud every sound is, as the user set it last.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Level {
    value: f32,
    muted: bool,
}

impl Default for Level {
    fn default() -> Self {
        Self { value: 1.0, muted: false }
    }
}

impl Level {
    fn now(self) -> f32 {
        if self.muted { 0.0 } else { self.value }
    }

    /// Dragged to nothing, it comes back as it was made.
    fn toggled(self) -> Self {
        match self {
            Self { muted: false, value } if value > 0.0 => Self { value, muted: true },
            Self { value, .. } => Self { value: if value > 0.0 { value } else { 1.0 }, muted: false },
        }
    }

    /// Easily back to as loud as it is.
    fn dragged(value: f32) -> Self {
        Self { value: if (value - 1.0).abs() < 0.06 { 1.0 } else { value }, muted: false }
    }
}

impl Ready {
    fn of(pcm: Pcm) -> Self {
        let clock = LiveText::new(clock(0.0, pcm.seconds()));
        let spot = Spot { frame: 0.into(), held: false.into(), moved: LiveRev::new(), clock };
        Self { pcm: Arc::new(pcm), spot }
    }

    fn show(&self, frame: u64) {
        self.spot.frame.store(frame, Relaxed);
        self.spot.moved.bump();
        let text = clock(frame as f64 / f64::from(self.pcm.rate), self.pcm.seconds());
        if *self.spot.clock.get() != *text {
            self.spot.clock.set_instant(text);
        }
    }

    fn share(&self) -> f32 {
        (self.spot.frame.load(Relaxed) as f64 / self.pcm.frames().max(1) as f64) as f32
    }
}

impl Tune {
    /// Takes over what the page says now. Whether there is something to decode.
    pub fn give(&mut self, node: &Node) -> bool {
        self.plays_itself = node.flag("autoPlay");
        if self.given == node.text("source") {
            return false;
        }
        self.hush();
        self.cancel.store(true, Relaxed);
        self.cancel = Arc::default();
        (self.given, self.sound) = (node.text("source").into(), Sound::None);
        (self.at, self.silent) = (0, false);
        !self.given.is_empty()
    }

    fn ready(&self) -> Option<&Arc<Ready>> {
        if let Sound::Ready(ready) = &self.sound { Some(ready) } else { None }
    }

    fn hush(&mut self) {
        if let Some(ready) = self.ready().filter(|_| self.playing).cloned() {
            self.at = ready.spot.frame.load(Relaxed);
        }
        (self.voice, self.playing) = (None, false);
        self.turn += 1;
    }

    fn seek(&mut self, frame: u64) {
        let Some(ready) = self.ready().cloned() else { return };
        self.at = frame.min(ready.pcm.frames().saturating_sub(1));
        if let Some(voice) = &self.voice {
            voice.seek(self.at);
        }
        ready.show(self.at);
    }
}

impl Drop for Tune {
    fn drop(&mut self) {
        self.cancel.store(true, Relaxed);
    }
}

/// `0:12 / 6:31`.
fn clock(at: f64, all: f64) -> String {
    // A short sound isn't "0:00" long.
    let (at, all) = (at as u64, (all.ceil() as u64).max(1));
    format!("{}:{:02} / {}:{:02}", at / 60, at % 60, all / 60, all % 60)
}

fn of<'a>(app: &'a mut Main, id: &str, key: &str) -> Option<&'a mut Tune> {
    app.plugins.open.get_mut(id)?.tunes.get_mut(key)
}

impl Main {
    /// Decodes the sounds the page asked for.
    pub fn plugin_tunes(&mut self, id: &str) {
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        for key in std::mem::take(&mut open.untuned) {
            let Some(tune) = open.tunes.get_mut(&key) else { continue };
            (tune.sound, tune.level) = (Sound::Broken, self.plugins.level);
            if !open.session.allowed("sound.play") {
                open.session.warn(format!("<audio> {key}: needs the capability sound.play"));
                continue;
            }
            let Some(Content::Sound(wem)) = open.session.kept(&tune.given) else {
                open.session.warn(format!("<audio> {key}: there is no sound {}", tune.given));
                continue;
            };
            tune.sound = Sound::Waits;
            let (cancel, turn) = (tune.cancel.clone(), tune.turn);
            let (own, name) = (id.to_string(), key);
            // Not through `self.run`: `open` is borrowed.
            let Some(handle) = self.handle.clone() else { continue };
            let jobs = self.jobs.clone();
            jobs.fetch_add(1, Relaxed);
            std::thread::spawn(move || {
                let opened = Pcm::open(&wem).map(|pcm| Arc::new(Ready::of(pcm)));
                let ready = opened.as_ref().ok().cloned();
                if let Some(ready) = ready.clone() {
                    let (own, name, cancel) = (own.clone(), name.clone(), cancel.clone());
                    handle.update(move |app: &mut Main, _| app.tune_ready(&own, &name, &cancel, turn, ready));
                }
                let drawn = Cell::new(Instant::now());
                let decoded = opened.and_then(|ready| {
                    let more = || {
                        if drawn.get().elapsed() > FILLS {
                            drawn.set(Instant::now());
                            ready.spot.moved.bump();
                        }
                    };
                    ready.pcm.decode(&wem, &cancel, more)
                });
                handle.update(move |app: &mut Main, _| {
                    jobs.fetch_sub(1, Relaxed);
                    if let Some(ready) = &ready {
                        ready.show(ready.spot.frame.load(Relaxed));
                    }
                    if let Err(error) = decoded {
                        app.tune_broken(&own, &name, &cancel, &error);
                    }
                });
            });
        }
    }

    fn tune_ready(&mut self, id: &str, key: &str, own: &Arc<AtomicBool>, turn: u64, ready: Arc<Ready>) {
        let Some(tune) = of(self, id, key).filter(|tune| Arc::ptr_eq(&tune.cancel, own)) else { return };
        tune.sound = Sound::Ready(ready);
        // Not over another one that was started meanwhile.
        if tune.plays_itself && tune.turn == turn {
            self.tune_play(id, key);
        }
    }

    /// What there was before the damage can be heard.
    fn tune_broken(&mut self, id: &str, key: &str, own: &Arc<AtomicBool>, error: &anyhow::Error) {
        let Some(tune) = of(self, id, key).filter(|tune| Arc::ptr_eq(&tune.cancel, own)) else { return };
        if tune.ready().is_none_or(|ready| ready.pcm.ready() == 0) {
            tune.hush();
            tune.sound = Sound::Broken;
        }
        if let Some(open) = self.plugins.open.get(id) {
            open.session.warn(format!("<audio> {key}: {error}"));
        }
    }

    fn tune_play(&mut self, id: &str, key: &str) {
        for tune in self.plugins.open.values_mut().flat_map(|open| open.tunes.values_mut()) {
            tune.hush();
        }
        let level = self.plugins.level.now();
        let Some(handle) = self.handle.clone() else { return };
        let Some(tune) = of(self, id, key) else { return };
        let Some(ready) = tune.ready().cloned() else { return };
        (tune.playing, tune.silent) = (true, false);
        let (at, turn) = (tune.at, tune.turn);
        let (id, key) = (id.to_string(), key.to_string());
        let tell = {
            let (ready, handle) = (ready.clone(), handle.clone());
            let (id, key) = (id.clone(), key.clone());
            move |now| match now {
                Now::At(frame) if !ready.spot.held.load(Relaxed) => ready.show(frame),
                Now::At(_) => {}
                Now::Ended | Now::Lost => {
                    let (id, key) = (id.clone(), key.clone());
                    handle.update(move |app: &mut Main, _| app.tune_over(&id, &key, turn, now == Now::Ended));
                }
            }
        };
        std::thread::spawn(move || {
            let voice = Voice::play(ready.pcm.clone(), at, level, tell);
            handle.update(move |app: &mut Main, _| {
                let level = app.plugins.level.now();
                // Paused again, or another one: the voice goes with this.
                let Some(tune) = of(app, &id, &key).filter(|tune| tune.turn == turn) else { return };
                match voice {
                    Ok(voice) => {
                        voice.set_level(level);
                        if tune.at != at {
                            voice.seek(tune.at);
                        }
                        tune.voice = Some(voice);
                    }
                    Err(error) => {
                        tracing::warn!("no sound: {error:?}");
                        tune.hush();
                        tune.silent = true;
                    }
                }
            });
        });
    }

    fn tune_over(&mut self, id: &str, key: &str, turn: u64, ended: bool) {
        let Some(tune) = of(self, id, key).filter(|tune| tune.turn == turn) else { return };
        tune.hush();
        if !ended {
            tune.silent = true;
            return;
        }
        tune.seek(0);
        let page = self.plugins.open.get(id).and_then(|open| open.page.clone());
        let node = page.as_ref().and_then(|page| page.find(&|node| node.kind == "audio" && node.text("key") == key));
        let handler = node.and_then(|node| node.handler("onEnd"));
        self.plugin_press(id, handler, vec![], false);
    }

    fn tune_toggle(&mut self, id: &str, key: &str) {
        match of(self, id, key) {
            Some(tune) if tune.playing => tune.hush(),
            Some(_) => self.tune_play(id, key),
            None => {}
        }
    }

    fn tune_level(&mut self, level: Level) {
        self.plugins.level = level;
        for tune in self.plugins.open.values_mut().flat_map(|open| open.tunes.values_mut()) {
            tune.level = level;
            if let Some(voice) = &tune.voice {
                voice.set_level(level.now());
            }
        }
    }
}

/// How high each of `bars` is, from a finer outline.
fn heights(outline: &[f32], bars: usize) -> impl Iterator<Item = f32> {
    (0..bars).map(move |bar| {
        let at = |bar: usize| bar * outline.len() / bars;
        outline[at(bar)..at(bar + 1).max(at(bar) + 1)].iter().copied().fold(0.0, f32::max)
    })
}

fn draw(ready: &Ready, [width, height]: [f32; 2], mut shape: Shape) -> Shape {
    let outline = ready.pcm.outline();
    let bars = (((width + GAP) / (BAR + GAP)) as usize).min(outline.len());
    let (played, there) = (ready.share() * width, ready.pcm.ready() as f32 / ready.pcm.frames().max(1) as f32 * width);
    for (bar, high) in heights(&outline, bars).enumerate() {
        let x = bar as f32 * (BAR + GAP);
        let high = (high * height).max(BAR);
        let bar = [x, (height - high) / 2.0, BAR, high];
        // The one that is being heard is partly lit.
        let lit = ((played - x) / (BAR + GAP)).clamp(0.0, 1.0);
        shape = shape.rounded_rect(bar, BAR / 2.0, theme::white(if x < there { 0.24 } else { 0.1 }));
        if lit > 0.0 {
            shape = shape.rounded_rect(bar, BAR / 2.0, theme::accent().alpha(lit));
        }
    }
    shape
}

impl Draw<'_> {
    pub fn tune(&self, node: &Node) -> El {
        let key: Rc<str> = node.text("key").into();
        let (id, place) = (self.id.clone(), format!("audio {key}"));
        let size = self.open.sizes.get(&place).copied();
        let frame = row().w_full().min_w(0.0).shrink().h(HEIGHT).center_y().gap(14.0).px(16.0).clip_x();
        let frame = frame.radius(theme::CARD_RADIUS).fill(theme::white(0.05)).border(1.0, theme::white(0.07));
        let frame = frame.on_layout(move |app: &mut Main, [_, _, width, height]: [f32; 4]| {
            if let Some(open) = app.plugins.open.get_mut(&*id) {
                open.sizes.insert(place.clone(), (width, height));
            }
        });
        let Some(tune) = self.open.tunes.get(&*key) else { return frame };
        let says = |words: String| frame.clone().center().child(line(words, SMALL, theme::muted()));
        let ready = match &tune.sound {
            Sound::None => return frame,
            Sound::Waits => return frame.center().child(widgets::busy(self.k, 24.0)),
            Sound::Broken => return says(t::sound::broken().into()),
            Sound::Ready(ready) => ready,
        };
        let (glyph, label) =
            if tune.playing { (&icons::PAUSE, t::sound::pause()) } else { (&icons::PLAY, t::sound::play()) };
        let (id, own) = (self.id.clone(), key.clone());
        let play = el().key("play").size(40.0, 40.0).shrink_by(0.0).center().radius(20.0);
        let play = play.fill(theme::accent_dark()).hover_fill(theme::accent().alpha(0.75)).role("button").label(label);
        let play = play.focusable(true).on_press(move |app: &mut Main, _: &mut Tx| app.tune_toggle(&id, &own));
        let play = play.child(rune::icon(glyph, 16.0).color(Color::WHITE));
        let middle: El = if tune.silent {
            row().key("silent").grow(1.0).min_w(0.0).child(line(t::sound::no_output(), SMALL, theme::muted()))
        } else {
            self.outline(&key, ready)
        };
        let time = line(&*ready.spot.clock.get(), SMALL, theme::muted()).live_text(&ready.spot.clock);
        // As wide as it gets, or the outline would move with the digits.
        let digits = clock(ready.pcm.seconds(), ready.pcm.seconds()).len();
        let time = row().key("time").child(time).w(digits as f32 * 6.6).shrink_by(0.0).justify_end();
        let level = tune.level;
        let (glyph, label) = match level.now() {
            0.0 => (&icons::VOLUME_DISABLED, t::sound::unmute()),
            value if value < 1.0 => (&icons::VOLUME1, t::sound::mute()),
            _ => (&icons::VOLUME3, t::sound::mute()),
        };
        let mute = icon_button(self.k, "mute", glyph, label, IconButtonVariant::Ghost, |app: &mut Main, _| {
            app.tune_level(app.plugins.level.toggled());
        });
        let roomy = size.is_none_or(|(width, _)| width >= ROOMY);
        let percent = format!("{:.0}%", level.now() * 100.0);
        let slider = roomy.then(|| {
            let slider = Slider::new(format!("volume-{key}"), level.now())
                .range(0.0..=LOUDEST)
                .keyboard_step(0.1)
                .label(t::sound::volume())
                .hide_label()
                .value_text(percent.clone())
                .fill()
                .on_change(|app: &mut Main, value: f32, _| app.tune_level(Level::dragged(value)));
            row().key("volume").w(88.0).shrink_by(0.0).center_y().child(slider.build(self.k))
        });
        // As wide as the most.
        let percent = line(percent, SMALL, theme::muted()).key("text");
        let percent = row().key("percent").w(34.0).shrink_by(0.0).justify_end().child(percent);
        let volume = row().key("sound").shrink_by(0.0).center_y().gap(6.0).child(mute).children(slider).child(percent);
        disabled(frame.child(play).child(middle).child(time).child(volume), node)
    }

    /// Press or drag to go there.
    fn outline(&self, key: &Rc<str>, ready: &Arc<Ready>) -> El {
        let own = ready.clone();
        let bars = canvas_with_live(&ready.spot.moved, move |size, _, shape| draw(&own, size, shape));
        let (id, name, of_drag) = (self.id.clone(), key.clone(), ready.clone());
        let drag = move |app: &mut Main, drag: &mut Drag, tx: &mut Tx| {
            let share = f64::from((drag.x / drag.w.max(1.0)).clamp(0.0, 1.0));
            let frame = (share * of_drag.pcm.frames() as f64) as u64;
            of_drag.spot.held.store(drag.phase != Phase::Up, Relaxed);
            of_drag.show(frame.min(of_drag.pcm.frames()));
            if drag.phase == Phase::Up
                && let Some(tune) = of(app, &id, &name)
            {
                tune.seek(frame);
            }
            tx.live_only();
        };
        let (id, name, of_keys) = (self.id.clone(), key.clone(), ready.clone());
        let keys = move |app: &mut Main, event: &KeyEvent, _: &mut Tx| {
            let way = match event.key {
                Key::Left => -STEP,
                Key::Right => STEP,
                _ => return false,
            };
            let Some(tune) = of(app, &id, &name) else { return false };
            let now = of_keys.spot.frame.load(Relaxed) as f64 + way * f64::from(of_keys.pcm.rate);
            tune.seek(now.max(0.0) as u64);
            true
        };
        let whole = col().key("outline").grow(1.0).min_w(0.0).h(44.0).role("slider").label(t::sound::position());
        whole.focusable(true).on_key(keys).on_drag(drag).child(bars.w_full().h_full())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_time_is_as_people_write_it() {
        assert_eq!(clock(0.0, 0.2), "0:00 / 0:01");
        assert_eq!(clock(72.9, 757.0), "1:12 / 12:37");
    }

    #[test]
    fn bars_show_the_loudest_below_them() {
        let outline = [0.1, 0.9, 0.2, 0.3, 1.0, 0.0];
        assert_eq!(heights(&outline, 3).collect::<Vec<_>>(), [0.9, 0.3, 1.0]);
        assert_eq!(heights(&outline, 6).collect::<Vec<_>>(), outline);
        assert_eq!(heights(&outline, 0).count(), 0);
    }

    #[test]
    fn stays_where_it_was_left() {
        let pcm = Pcm::new(8000, 1, &[1; 16000]);
        let mut tune = Tune::default();
        tune.sound = Sound::Ready(Arc::new(Ready::of(pcm)));
        tune.seek(8000);
        let ready = tune.ready().unwrap().clone();
        assert_eq!((&*ready.spot.clock.get(), ready.share()), ("0:01 / 0:02", 0.5));
        // While it plays, the voice says where it is.
        tune.playing = true;
        ready.show(12000);
        tune.hush();
        assert!(tune.at == 12000 && !tune.playing);
        // Not past the end: there it would be over at once.
        tune.seek(u64::MAX);
        assert_eq!(tune.at, 15999);
    }

    #[test]
    fn silence_is_undone_by_the_same_button() {
        let loud = Level { value: 2.0, muted: false };
        assert!(loud.toggled().now() == 0.0 && loud.toggled().toggled() == loud);
        assert_eq!(Level::dragged(0.0).toggled().now(), 1.0);
        assert_eq!(Level::dragged(1.04).now(), 1.0);
        assert_eq!(Level { value: 2.0, muted: true }.now(), 0.0);
    }
}
