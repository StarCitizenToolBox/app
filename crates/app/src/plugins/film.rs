//! `<video>`: one of the plugin's MP4 files, without controls, which are the
//! page's. It plays while it is in sight of a window that is, and no more than
//! two do at a time, whichever page they are on: those that began last.

use super::draw::{Draw, Path};
use super::look;
use super::photos::Job;
use crate::state::Main;
use rune::{Color, El, IntersectionSpec, SurfaceFit, Tx, col, el, icon};
use sctoolbox_plugins::style::{self, Fit};
use sctoolbox_plugins::tree::Node;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{line, styled};
use sctoolbox_video::{Event, Facts, Film, Play, Wrong};
use serde_json::{Value as Json, json};
use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

/// Playing at a time. What one costs is known, and games run beside it.
const AT_ONCE: usize = 2;
/// How often a page is told where its video is.
const TICK: Duration = Duration::from_millis(250);
/// With less room only the sign is shown, and what it means is its help.
const ROOMY: (f32, f32) = (260.0, 130.0);

/// Runs while a page wants to know.
/// The number of the thread that asks; 0 for none.
pub type Clock = Arc<AtomicU64>;

#[derive(Default)]
pub struct Screen {
    asset: String,
    sight: Sight,
    /// Which film says something: what one before it said is nothing now.
    turn: u64,
    playing: bool,
    looping: bool,
    muted: bool,
    volume: f32,
    /// What the page said last, and where to go for it.
    time: Option<f64>,
    jump: Option<f64>,
    seen: bool,
    /// It played to its end and waits to be started again.
    over: bool,
    /// When it began: greater is later. Nothing while it has no reason to play.
    since: Option<u64>,
    runs: bool,
}

#[derive(Default)]
enum Sight {
    /// It was never in sight.
    #[default]
    None,
    /// The job is over when it isn't any more.
    Opening(Film, #[allow(dead_code)] Job),
    Ready(Film, Facts),
    Failed(Wrong),
}

fn next() -> u64 {
    static TURN: AtomicU64 = AtomicU64::new(1);
    TURN.fetch_add(1, Relaxed)
}

impl Screen {
    /// Takes over what the page says now.
    pub fn give(&mut self, node: &Node) {
        if self.asset != node.text("asset") {
            *self = Self { asset: node.text("asset").into(), seen: self.seen, ..Self::default() };
        }
        let playing = node.flag("playing");
        // A second press on "play" begins anew.
        self.over &= playing && self.playing;
        (self.playing, self.looping) = (playing, node.flag("loop"));
        self.muted = node.props.get("muted") != Some(&Json::Bool(false));
        self.volume = node.number("volume").unwrap_or(1.0).clamp(0.0, 1.0);
        let time = node.amount("time").filter(|time| time.is_finite());
        if self.time != time {
            (self.time, self.jump) = (time, time);
            self.over &= time.is_none();
        }
    }

    fn film(&self) -> Option<&Film> {
        match &self.sight {
            Sight::Opening(film, _) | Sight::Ready(film, _) => Some(film),
            _ => None,
        }
    }

    /// `hidden` is its page. Keeps when it began.
    fn wants(&mut self, hidden: bool) -> Option<u64> {
        let wants = self.playing && self.seen && !hidden && !self.over && !matches!(self.sight, Sight::Failed(_));
        self.since = wants.then(|| self.since.unwrap_or_else(next));
        self.since
    }
}

/// The last that began, in any order.
fn first(mut wanted: Vec<u64>) -> Vec<u64> {
    wanted.sort_unstable_by_key(|since| Reverse(*since));
    wanted.truncate(AT_ONCE);
    wanted
}

fn is_hidden(app: &Main, id: &str) -> bool {
    let Some(open) = app.plugins.open.get(id) else { return true };
    if open.has_window() { open.hidden } else { app.plugins.hidden }
}

impl Main {
    /// A window came into sight or left it.
    pub fn plugin_visible(&mut self, visible: bool, tx: &mut Tx) {
        match super::window::id_of(tx.window_key()) {
            Some(id) => {
                if let Some(open) = self.plugins.open.get_mut(id) {
                    open.hidden = !visible;
                }
            }
            None => self.plugins.hidden = !visible,
        }
        self.plugin_films();
        tx.live_only();
    }

    /// Opens the videos that came into sight, and lets those play that may.
    pub fn plugin_films(&mut self) {
        let Some(handle) = self.handle.clone() else { return };
        let ids: Vec<String> = self.plugins.open.keys().cloned().collect();
        let hidden: Vec<bool> = ids.iter().map(|id| is_hidden(self, id)).collect();
        let mut wanted = Vec::new();
        for (id, hidden) in ids.iter().zip(&hidden) {
            let screens = self.plugins.open.get_mut(id).into_iter().flat_map(|open| open.screens.values_mut());
            wanted.extend(screens.filter_map(|screen| screen.wants(*hidden)));
        }
        let may = first(wanted);
        let (mut told, mut lost) = (false, Vec::new());
        for id in &ids {
            let Some(open) = self.plugins.open.get_mut(id) else { continue };
            let sounds = open.session.allowed("sound.play");
            for (key, screen) in &mut open.screens {
                screen.runs = screen.since.is_some_and(|since| may.contains(&since));
                let level = if screen.muted || !sounds { 0.0 } else { screen.volume };
                let play = Play { playing: screen.runs || screen.over, looping: screen.looping, level };
                if matches!(screen.sight, Sight::None) && screen.seen {
                    screen.turn = next();
                    if !screen.muted && !sounds {
                        open.session.warn(format!("<video> {key}: to be heard it needs the capability sound.play"));
                    }
                    let Some(file) = open.package.asset_reader(&screen.asset) else {
                        let why = Wrong::Read(format!("there is no assets/{}", screen.asset));
                        lost.push((id.clone(), key.clone(), screen.turn, why));
                        continue;
                    };
                    let (handle, own, name, turn) = (handle.clone(), id.clone(), key.clone(), screen.turn);
                    let film = Film::open(file, play, move |event| {
                        let (own, name) = (own.clone(), name.clone());
                        handle.update(move |app: &mut Main, _| app.film_says(&own, &name, turn, event));
                    });
                    screen.sight = Sight::Opening(film, Job::new(&self.jobs));
                }
                let jump = screen.film().and(screen.jump);
                if let Some(film) = screen.film() {
                    film.set(play);
                    if let Some(to) = jump {
                        film.seek(to.max(0.0));
                    }
                }
                screen.jump = screen.jump.filter(|_| jump.is_none());
                let page = open.page.as_deref();
                told |= screen.runs && page.is_some_and(|page| handler(page, key, "onTime").is_some());
            }
        }
        for (id, key, turn, why) in lost {
            self.film_says(&id, &key, turn, Event::Failed(why));
        }
        if told && self.plugins.clock.load(Relaxed) == 0 {
            let (clock, number) = (self.plugins.clock.clone(), next());
            clock.store(number, Relaxed);
            std::thread::spawn(move || {
                while clock.load(Relaxed) == number {
                    std::thread::sleep(TICK);
                    handle.update(move |app: &mut Main, tx| app.film_tick(number, tx));
                }
            });
        }
    }

    fn film_tick(&mut self, number: u64, tx: &mut Tx) {
        tx.live_only();
        if self.plugins.clock.load(Relaxed) != number {
            return;
        }
        let mut told = false;
        for open in self.plugins.open.values() {
            let Some(page) = &open.page else { continue };
            for (key, screen) in &open.screens {
                let Sight::Ready(film, _) = &screen.sight else { continue };
                if let Some(handler) = handler(page, key, "onTime").filter(|_| screen.runs) {
                    told = true;
                    open.session.happened(handler, json!({ "type": "time", "seconds": film.now() }));
                }
            }
        }
        if !told {
            self.plugins.clock.store(0, Relaxed);
        }
    }

    fn film_says(&mut self, id: &str, key: &str, turn: u64, event: Event) {
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        let Some(screen) = open.screens.get_mut(key).filter(|screen| screen.turn == turn) else { return };
        let (name, said) = match event {
            Event::Ready(facts) => {
                screen.sight = match std::mem::take(&mut screen.sight) {
                    Sight::Opening(film, _) => Sight::Ready(film, facts),
                    other => other,
                };
                let Facts { width, height, seconds, .. } = facts;
                ("onLoad", json!({ "type": "load", "width": width, "height": height, "seconds": seconds }))
            }
            Event::Ended => {
                screen.over = true;
                ("onEnd", json!({ "type": "end" }))
            }
            Event::Failed(wrong) => {
                open.session.warn(format!("<video> {key}: {wrong}"));
                let problem = if wrong == Wrong::NoDecoder { "decoder" } else { "file" };
                let said = json!({ "type": "error", "problem": problem, "message": wrong.to_string() });
                screen.sight = Sight::Failed(wrong);
                ("onError", said)
            }
        };
        if let Some(handler) = open.page.as_deref().and_then(|page| handler(page, key, name)) {
            open.session.happened(handler, said);
        }
        // Another one may play now.
        self.plugin_films();
    }

    fn film_seen(&mut self, id: &str, key: &str, seen: bool) {
        let screen = self.plugins.open.get_mut(id).and_then(|open| open.screens.get_mut(key));
        if screen.is_some_and(|screen| std::mem::replace(&mut screen.seen, seen) != seen) {
            self.plugin_films();
        }
    }
}

fn handler(page: &Node, key: &str, name: &str) -> Option<u64> {
    page.find(&|node| node.kind == "video" && node.text("key") == key)?.handler(name)
}

/// What is wrong, and what helps.
fn words(wrong: &Wrong) -> (&'static str, Option<&'static str>) {
    match wrong {
        Wrong::NoDecoder if cfg!(windows) => (t::video::no_decoder(), Some(t::video::no_decoder_windows())),
        Wrong::NoDecoder => (t::video::no_decoder(), Some(t::video::no_decoder_linux())),
        Wrong::File(_) | Wrong::Read(_) => (t::video::broken(), None),
    }
}

fn message(wrong: &Wrong, roomy: bool) -> El {
    let (title, help) = words(wrong);
    let sign = icon(&icons::VIDEO, 24.0).color(theme::white(0.7)).key("sign");
    let card = col().key("message").w_full().h_full().center().gap(6.0).px(20.0).fill(Color::srgba(0x0B11_18B0));
    let card = card.role("status").label(title);
    if !roomy {
        return card.help(help.unwrap_or(title)).child(sign);
    }
    let help =
        help.map(|help| styled(help, SMALL, theme::white(0.72)).key("help").max_w(420.0).align(rune::Align::Center));
    card.child(sign).child(line(title, BODY, theme::ink()).key("title")).children(help)
}

impl Draw<'_> {
    /// Where its style doesn't say how high it is, it is as high as its shape asks for.
    pub fn film(&mut self, node: &Node, path: &Path) -> El {
        let mut style = (*self.look(node).unwrap_or_default()).clone();
        let key = node.text("key").to_string();
        let screen = self.open.screens.get(&key);
        let ready = screen.and_then(|screen| match &screen.sight {
            Sight::Ready(film, facts) => Some((film, *facts)),
            _ => None,
        });
        let poster = self.open.image(node.text("poster"), 0.0).cloned();
        let free = style.flex.or(style.grow).is_none() && style.absolute != Some(true) && style.aspect.is_none();
        if free && (style.width.is_none() || style.height.is_none()) {
            let poster = poster.as_ref().map(rune::Pixels::size);
            let (width, height) = ready.map(|(_, facts)| (facts.width, facts.height)).or(poster).unwrap_or((16, 9));
            style.aspect = Some(width as f32 / height.max(1) as f32);
            if style.height.is_none() {
                style.width.get_or_insert(style::Length::Share(1.0));
            }
        }
        let fit: SurfaceFit = look::fitted(style.fit.unwrap_or(Fit::Contain));
        let frame = self.dressed(el().shrink(), &style);
        let frame = match style.radius {
            Some(radii) => frame.clip_corners(radii),
            None => frame.clip_soft(0.0),
        };
        let frame = if style.background.is_none() { frame.fill(theme::white(0.05)) } else { frame };
        let all = |name: &'static str| el().key(name).w_full().h_full().inert();
        let place = format!("video {key}");
        let content = match (ready, &poster) {
            (Some((film, _)), _) => Some(film.draw(all("film"), fit)),
            (None, Some(poster)) => Some(all("poster").pixels_fit(poster, fit)),
            (None, None) => None,
        };
        let wrong = screen.and_then(|screen| if let Sight::Failed(wrong) = &screen.sight { Some(wrong) } else { None });
        let roomy = |(width, height): (f32, f32)| width >= ROOMY.0 && height >= ROOMY.1;
        let roomy = self.open.sizes.get(&place).copied().is_none_or(roomy);
        let over =
            wrong.map(|wrong| el().key("over").absolute(0.0, 0.0).w_full().h_full().child(message(wrong, roomy)));
        let frame = match node.text("label") {
            "" if node.handler("onPress").is_none() && wrong.is_none() => frame.a11y_hidden(),
            label => frame.role("img").label(label),
        };
        let frame = self.hearing(frame.children(content).children(over), node, path);
        let (id, own) = (self.id.clone(), key.clone());
        let frame = frame.on_intersection(IntersectionSpec::new(), move |app: &mut Main, seen, tx| {
            app.film_seen(&id, &own, seen.is_intersecting);
            tx.live_only();
        });
        // Also when another page is shown in its place.
        let id = self.id.clone();
        let frame = frame.on_unmount(move |app: &mut Main, tx: &mut Tx| {
            app.film_seen(&id, &key, false);
            tx.live_only();
        });
        let id = self.id.clone();
        frame.chain_on_layout_tx(move |app: &mut Main, [_, _, width, height]: [f32; 4], tx: &mut Tx| {
            let size = (width, height);
            let known = app.plugins.open.get_mut(&*id).and_then(|open| open.sizes.insert(place.clone(), size));
            if known == Some(size) {
                tx.live_only();
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(props: Json) -> Node {
        let mut node = Node::default();
        node.kind = "video".into();
        node.props = Arc::new(props.as_object().unwrap().clone().into_iter().collect());
        node
    }

    #[test]
    fn two_play_and_the_last_come_first() {
        assert_eq!(first(vec![3, 9, 1, 7]), [9, 7]);
        assert_eq!(first(vec![4]), [4]);

        let mut screen = Screen::default();
        screen.give(&node(json!({ "asset": "a.mp4", "playing": true })));
        assert!(screen.muted && screen.wants(false).is_none());
        screen.seen = true;
        let began = screen.wants(false).unwrap();
        assert_eq!(screen.wants(false), Some(began));
        assert_eq!(screen.wants(true), None);
        assert!(screen.wants(false).unwrap() > began);
    }

    #[test]
    fn an_ended_one_waits_to_be_started() {
        let mut screen = Screen { seen: true, ..Screen::default() };
        let give = |screen: &mut Screen, more: Json| {
            let mut props = json!({ "asset": "a.mp4", "playing": true });
            props.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            screen.give(&node(props));
        };
        give(&mut screen, json!({}));
        screen.over = true;
        give(&mut screen, json!({ "volume": 0.5 }));
        assert!(screen.wants(false).is_none());
        give(&mut screen, json!({ "playing": false }));
        give(&mut screen, json!({}));
        assert!(screen.wants(false).is_some());
        // Or to go somewhere else in it.
        screen.over = true;
        give(&mut screen, json!({ "time": 2 }));
        assert!(screen.jump == Some(2.0) && screen.wants(false).is_some());
        screen.jump = None;
        give(&mut screen, json!({ "time": 2 }));
        assert!(screen.jump.is_none());
        // Another file is another video.
        screen.sight = Sight::Failed(Wrong::NoDecoder);
        assert!(screen.wants(false).is_none());
        give(&mut screen, json!({ "asset": "b.mp4", "muted": false }));
        assert!(screen.wants(false).is_some() && !screen.muted && screen.jump.is_none());
    }
}
