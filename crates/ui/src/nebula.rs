//! The nebula behind every window and dialog: four soft clouds that drift
//! slowly. The renderer runs the loops, a few frames a second; they stop
//! while the window is unfocused and under reduced motion.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use rune::{Beat, Color, El, LoopSpec, Sequence, el};

/// Steps of one round of a cloud's path.
const STEPS: usize = 12;
type Path = [Beat; STEPS + 1];

struct Cloud {
    /// Where it rests, in fractions of the area.
    anchor: [f32; 2],
    /// In fractions of the area's longer side.
    radius: f32,
    color: u32,
    /// Where on its path it starts, in points from the anchor.
    start: [f32; 2],
    path: &'static Path,
}

const fn base() -> Color {
    Color { r: 0.00152, g: 0.00243, b: 0.00402, a: 1.0 }
}

/// `sin` at a multiple of 30° (`const fn`s can't call the real one).
const fn sine(step: usize) -> f32 {
    const QUARTER: [f32; 4] = [0.0, 0.5, 0.866_025_4, 1.0];
    match step % STEPS {
        s @ 0..=3 => QUARTER[s],
        s @ 4..=6 => QUARTER[6 - s],
        s @ 7..=9 => -QUARTER[s - 6],
        s => -QUARTER[12 - s],
    }
}

/// An ellipse around the anchor in `seconds`, from `phase` steps on, relative
/// to its start.
const fn ellipse(seconds: f64, drift: [f32; 2], phase: usize) -> Path {
    let mut path = [Beat::new(0.0); STEPS + 1];
    let mut i = 0;
    while i <= STEPS {
        let x = drift[0] * (sine(phase + i) - sine(phase));
        let y = drift[1] * (sine(phase + i + 3) - sine(phase + 3));
        let beat = Beat::new(seconds * i as f64 / STEPS as f64);
        path[i] = beat.translate(x, y).easing(rune::Easing::Linear);
        i += 1;
    }
    path
}

const fn start(drift: [f32; 2], phase: usize) -> [f32; 2] {
    [drift[0] * sine(phase), drift[1] * sine(phase + 3)]
}

const TEAL: [f32; 2] = [220.0, 150.0];
const EMBER: [f32; 2] = [180.0, 200.0];
const VIOLET: [f32; 2] = [260.0, 130.0];
const BLUE: [f32; 2] = [240.0, 160.0];
static TEAL_PATH: Path = ellipse(37.0, TEAL, 0);
static EMBER_PATH: Path = ellipse(45.0, EMBER, 4);
static VIOLET_PATH: Path = ellipse(52.0, VIOLET, 8);
static BLUE_PATH: Path = ellipse(31.0, BLUE, 2);

static CLOUDS: [Cloud; 4] = [
    Cloud { anchor: [0.14, 0.18], radius: 0.62, color: 0x268C_AA99, start: start(TEAL, 0), path: &TEAL_PATH },
    Cloud { anchor: [0.86, 0.26], radius: 0.52, color: 0xD66E_3080, start: start(EMBER, 4), path: &EMBER_PATH },
    Cloud { anchor: [0.55, 1.05], radius: 0.64, color: 0x5040_AA8C, start: start(VIOLET, 8), path: &VIOLET_PATH },
    Cloud { anchor: [0.38, 0.55], radius: 0.38, color: 0x1E5A_8C40, start: start(BLUE, 2), path: &BLUE_PATH },
];

static MOVING: AtomicBool = AtomicBool::new(true);

/// The setting for all windows; off keeps every nebula still.
pub fn set_moving(moving: bool) {
    MOVING.store(moving, Ordering::Relaxed);
}

/// How far the clouds move against the window: 1 would pin them to the screen.
const PARALLAX: f32 = 0.35;
/// Where the main window is on the screen, as bits of `f32`.
static PLACE: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

/// The window was moved: every nebula stays behind a little. Says whether they
/// have to be drawn again.
pub fn set_place(place: [f32; 2]) -> bool {
    let before = PLACE.each_ref().map(|at| f32::from_bits(at.load(Ordering::Relaxed)));
    PLACE.iter().zip(place).for_each(|(at, value)| at.store(value.to_bits(), Ordering::Relaxed));
    before != place && MOVING.load(Ordering::Relaxed)
}

/// A cloud that leaves at one edge comes back at the other, out of sight
/// meanwhile.
fn wrap(value: f32, extent: f32, radius: f32) -> f32 {
    (value + radius).rem_euclid(extent + radius * 2.0) - radius
}

/// Fills `width` by `height` points at its parent's corner.
pub fn nebula(width: f32, height: f32, drifting: bool) -> El {
    let moving = MOVING.load(Ordering::Relaxed);
    let drifting = drifting && moving;
    let place = PLACE.each_ref().map(|at| if moving { f32::from_bits(at.load(Ordering::Relaxed)) } else { 0.0 });
    let clouds = CLOUDS.iter().enumerate().map(|(i, cloud)| {
        let radius = cloud.radius * width.max(height);
        let color = Color::srgba(cloud.color);
        let x = wrap(cloud.anchor[0] * width + cloud.start[0] - place[0] * PARALLAX, width, radius) - radius;
        let y = wrap(cloud.anchor[1] * height + cloud.start[1] - place[1] * PARALLAX, height, radius) - radius;
        let glow = el().key(format!("cloud{i}")).absolute(x, y).size(radius * 2.0, radius * 2.0).radial_gradient(
            [0.5, 0.5],
            [radius, radius],
            [(0.0, color), (1.0, color.alpha(0.0))],
        );
        if drifting { glow.looping(LoopSpec::sequence(Sequence::new(cloud.path).repeating().fps(15.0))) } else { glow }
    });
    el().key("nebula")
        .absolute(0.0, 0.0)
        .size(width, height)
        .fill(base())
        .clip_x()
        .clip_y()
        .a11y_hidden()
        .children(clouds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clouds_come_back_out_of_sight() {
        assert!((wrap(100.0, 1000.0, 50.0) - 100.0).abs() < 0.01);
        // Just left at the left edge, and in again at the right one.
        assert!((wrap(-49.0, 1000.0, 50.0) + 49.0).abs() < 0.01);
        assert!((wrap(-51.0, 1000.0, 50.0) - 1049.0).abs() < 0.01);
    }
}
