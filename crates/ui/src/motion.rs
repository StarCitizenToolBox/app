//! Movement, as the v3 app had it: how pages, lists and dialogs come in, cards
//! that lean towards the pointer, pictures that take turns.
//!
//! Everything runs on rune's clock without rebuilding the page, and turns into
//! short fades where the system asks for less motion.

use crate::theme;
use rune::{Beat, Color, Curve, Easing, Edge, El, Live, Sequence, Transition, el};
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

const FAST: f32 = 0.167;
const SLOW: f32 = 0.358;

/// A page takes the place of another: up from a quarter of its height, while
/// it fades in. The old one is gone at once.
pub fn page(page: El, height: f32) -> El {
    let insertion = Transition::offset(0.0, height * 0.25).combined(Transition::opacity());
    page.transition(Transition::asymmetric(insertion, Transition::none()))
        .transition_motion(Curve::ease_in_out(FAST), Curve::Instant)
}

/// A page comes over the one before it from the bottom, and goes back there.
pub fn sheet(page: El) -> El {
    let motion = Curve::ease_in_out(0.15);
    page.transition(Transition::move_edge(Edge::Bottom).fade_last(0.01)).transition_motion(motion, motion)
}

/// One of two pages that lie below each other. `lower` is the second.
pub fn leaf(page: El, lower: bool) -> El {
    let motion = Curve::tween(0.3, Easing::EASE);
    let edge = if lower { Edge::Bottom } else { Edge::Top };
    page.transition(Transition::move_edge(edge)).transition_motion(motion, motion)
}

/// What takes another's place while both fade.
pub fn fade(content: El, seconds: f32) -> El {
    let motion = Curve::tween(seconds, Easing::LINEAR);
    content.transition(Transition::opacity()).transition_motion(motion, motion)
}

/// Opens and closes what is below something else, which makes room for it.
pub fn unfold(key: &'static str, content: El, open: bool) -> El {
    let frame = el().key(key).w_full().animated_height_auto(open, Curve::tween(0.13, Easing::EASE)).child(content);
    if open { frame } else { frame.inert().a11y_hidden() }
}

/// The height of a dialog that changes with what is in it.
pub fn height(panel: El, height: f32) -> El {
    panel.animated_height(height, Curve::tween(0.13, Easing::EASE))
}

/// An entry of a list or grid: one after the other they rise and fade in.
pub fn item(item: El, index: usize) -> El {
    // What is further down isn't on the screen; it shouldn't be late there.
    let delay = index.min(14) as f32 * 0.05;
    let insertion = Transition::offset(0.0, 20.0).combined(Transition::opacity());
    item.transition(Transition::asymmetric(insertion, Transition::none()))
        .transition_motion(Curve::tween(0.23, Easing::cubic(0.215, 0.61, 0.355, 1.0)), Curve::Instant)
        .enter_delay(delay)
}

/// A dialog's panel settles into its place. The window around it fades, see
/// [`veil`].
pub fn dialog(panel: El) -> El {
    let motion = Curve::tween(FAST, Easing::EASE_OUT);
    let transition = Transition::scale(1.03).combined(Transition::opacity());
    panel.transition(transition).transition_motion(motion, motion)
}

pub fn veil(layer: El) -> El {
    let motion = Curve::tween(FAST, Easing::EASE_OUT);
    layer.transition(Transition::opacity()).transition_motion(motion, motion)
}

/// The mark beside the chosen entry of the navigation: it leaves the old entry
/// towards the new one, then comes out there. `down` is the way to the new one.
pub fn mark(mark: El, down: bool) -> El {
    let way = if down { 10.0 } else { -10.0 };
    let (from, to) = (Transition::offset(0.0, -way), Transition::offset(0.0, way));
    let both = Transition::asymmetric(from.combined(Transition::opacity()), to.combined(Transition::opacity()));
    let half = Curve::ease_in_out(SLOW / 2.0);
    mark.transition(both).transition_motion(half, half).enter_delay(SLOW / 2.0)
}

/// What a leaning card follows.
#[derive(Clone)]
struct Lean {
    /// Around the horizontal and the vertical axis, in radians.
    x: Live<f32>,
    y: Live<f32>,
    /// Where the light is, and how bright.
    light: Live<[f32; 2]>,
    bright: Live<f32>,
}

thread_local! {
    /// By the card's key. Kept: a page has a handful of them.
    static LEANS: RefCell<HashMap<String, Lean>> = RefCell::default();
}

/// Lets a card of this `size` lean: the corner under the pointer comes nearer,
/// and light falls on the one across. `key` is the card's own in the program.
pub fn lean(card: El, key: &str, size: (f32, f32), radius: f32) -> El {
    const ANGLE: f32 = 10.0 * std::f32::consts::PI / 180.0;
    const BRIGHT: f32 = 0.25;
    let (width, height) = size;
    let new = || Lean {
        x: Live::new(0.0),
        y: Live::new(0.0),
        light: Live::new([width / 2.0, height / 2.0]),
        bright: Live::new(0.0),
    };
    let lean = LEANS.with_borrow_mut(|leans| leans.entry(key.to_owned()).or_insert_with(new).clone());
    let (moved, left) = (lean.clone(), lean.clone());
    let follow = Curve::tween(0.15, Easing::EASE_OUT);
    let reach = 2.0 * width.min(height);
    let stops = [(0.01, 0.95), (0.4, 0.85), (0.75, 0.5), (0.99, 0.0)];
    let glow = el()
        .key("light")
        .absolute(-reach, -reach)
        .size(2.0 * reach, 2.0 * reach)
        .radial_gradient([0.5, 0.5], reach, stops.map(|(at, alpha)| (at, Color::WHITE.alpha(alpha))))
        .live_offset(lean.light.smooth_with(follow))
        .live_opacity(lean.bright.smooth_with(follow));
    let light = el().key("lights").absolute(0.0, 0.0).w_full().h_full().clip_rounded(radius).inert().child(glow);
    card.perspective(2.0 * width.max(height))
        .live_rotate_x(lean.x.smooth_with(follow))
        .live_rotate_y(lean.y.smooth_with(follow))
        .on_pointer_move_any(move |pointer, tx| {
            // From the middle to the edges: 0 to 1.
            let part = |at: f32, size: f32| (1.0 - 2.0 * at / size.max(1.0)).clamp(-1.0, 1.0);
            let (right, down) = (part(pointer.x, pointer.w), part(pointer.y, pointer.h));
            moved.x.set(-down * ANGLE);
            moved.y.set(right * ANGLE);
            moved.light.set([pointer.w - pointer.x, pointer.h - pointer.y]);
            moved.bright.set(right.abs().max(down.abs()) * BRIGHT);
            tx.live_only();
        })
        .on_hover_change_any(move |inside, tx| {
            if !inside {
                left.x.set(0.0);
                left.y.set(0.0);
                left.bright.set(0.0);
            }
            tx.live_only();
        })
        .child(light)
}

/// Something is being worked on: an arc runs around, grows to half a circle
/// and shrinks again.
pub fn ring(size: f32) -> El {
    const fn beat(at: f64, degrees: f32) -> Beat {
        Beat::new(at).rotate(degrees * std::f32::consts::PI / 180.0).easing(Easing::LINEAR)
    }
    // Where the arc starts, and where the half circle is that shows it.
    static START: [Beat; 3] = [beat(0.0, 0.0), beat(1.0, 450.0), beat(2.0, 1080.0)];
    static LENGTH: [Beat; 3] = [beat(0.0, -180.0), beat(1.0, 0.0), beat(2.0, -180.0)];
    let turning =
        |key: &str, beats| el().key(key.to_owned()).size(size, size).sequence(Sequence::new(beats).repeating());
    let width = (size * 0.15).min(4.5);
    let half = size / 2.0;
    let dot =
        |y: f32| el().absolute(half - width / 2.0, y).size(width, width).radius(width / 2.0).fill(theme::accent());
    let circle = el().size(size, size).radius(half).border(width, theme::accent());
    // The right half of a circle, turned; the frame shows what is right of the
    // start.
    let arc = el().key("arc").absolute(half, 0.0).size(half, size).clip_rounded(0.0).child(circle.absolute(-half, 0.0));
    let length = turning("length", &LENGTH).absolute(-half, 0.0).child(arc);
    let frame = el().key("frame").absolute(half, 0.0).size(half, size).clip_rounded(0.0).child(length);
    let end = turning("end", &LENGTH).absolute(0.0, 0.0).child(dot(size - width).key("dot"));
    let turn = turning("turn", &START).child(frame).child(dot(0.0).key("dot")).child(end);
    el().size(size, size).a11y_hidden().child(turn)
}

/// Milliseconds since 1970.
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_millis() as i64)
}

/// Pictures that take turns. The time decides which one is shown, so nothing
/// has to count while nobody looks.
#[derive(Default)]
pub struct Turns {
    /// Shown at `since`. Counts on without end: see [`Self::at`].
    first: i64,
    /// `None` while they stand still.
    since: Option<i64>,
    back: bool,
}

impl Turns {
    const EVERY: i64 = 5000;

    pub fn run(&mut self) {
        self.since = Some(now());
    }

    /// Which turn it is at `now`. The remainder by their number is the one to
    /// show.
    pub fn at(&self, now: i64) -> i64 {
        self.first + self.since.map_or(0, |since| (now - since).max(0) / Self::EVERY)
    }

    /// When the next one comes, for `Cx::wake_at_unix`.
    pub fn next(&self, now: i64) -> Option<i64> {
        self.since.map(|since| since + ((now - since).max(0) / Self::EVERY + 1) * Self::EVERY)
    }

    /// Stands still, as under the pointer, or goes on.
    pub fn hold(&mut self, hold: bool) {
        let now = now();
        self.first = self.at(now);
        self.since = (!hold).then_some(now);
        self.back = false;
    }

    pub fn step(&mut self, by: i64) {
        let now = now();
        self.first = self.at(now) + by;
        self.since = self.since.map(|_| now);
        self.back = by < 0;
    }

    /// Of `count` pictures, the one to show at `now` in a frame of this
    /// `size`; `picture` gets its place.
    pub fn frame(&self, size: (f32, f32), count: usize, now: i64, picture: impl FnOnce(usize) -> El) -> El {
        let turn = if count > 1 { self.at(now) } else { 0 };
        let (from, to) = if self.back { (Edge::Leading, Edge::Trailing) } else { (Edge::Trailing, Edge::Leading) };
        let leave = Transition::move_edge(to).fade_last(0.01);
        let motion = Curve::tween(0.3, Easing::EASE);
        let shown = picture(turn.rem_euclid(count.max(1) as i64) as usize)
            .key(format!("turn{turn}"))
            .absolute(0.0, 0.0)
            .size(size.0, size.1)
            .transition(Transition::asymmetric(Transition::move_edge(from), leave))
            .transition_motion(motion, motion);
        el().size(size.0, size.1).clip_rounded(0.0).child_exit(leave).child_exit_motion(motion).child(shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_follow_the_clock() {
        let mut turns = Turns::default();
        assert_eq!((turns.at(1 << 40), turns.next(5)), (0, None));
        turns.since = Some(1000);
        assert_eq!([1000, 5999, 6000, 16_000].map(|now| turns.at(now)), [0, 0, 1, 3]);
        assert_eq!([1000, 5999, 6000].map(|now| turns.next(now)), [Some(6000), Some(6000), Some(11_000)]);
        // The clock was set back.
        assert_eq!(turns.at(0), 0);
        turns.hold(true);
        let held = turns.first;
        turns.step(-1);
        assert_eq!((turns.at(i64::MAX), turns.next(0)), (held - 1, None));
        turns.hold(false);
        assert!(turns.next(now()).is_some());
    }
}
