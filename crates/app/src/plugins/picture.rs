//! What a plugin drew on a canvas, as shapes, text and pictures of rune's. The
//! script isn't asked for anything here: the last picture stays until the next.

use super::look::{self, cap_of};
use rune::native_surface::{ByteFrame, ColorInfo, Format, PlaneRecycler};
use rune::{
    Color, El, ImageFilter, NativeSurface, Pixels, Shape, ShapeGradient, SurfaceFit, TextStyle, canvas, el, text,
};
use sctoolbox_plugins::canvas::{
    Contour, Drawn, Gradient, Image, Ink, Item, Join, Letters, Line, Live, Matrix, Paint, Picture, Source, Text,
};
use sctoolbox_plugins::{fonts, style};
use sctoolbox_ui::theme;
use std::cell::RefCell;
use std::collections::HashMap;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Dashes of one picture; a line drawn with more is whole.
const MOST_DASHES: usize = 20_000;

/// Pictures a script draws, on the graphics card as long as it uses them.
#[derive(Default)]
pub struct Shown(RefCell<HashMap<u64, (Weak<Image>, Sight)>>);

#[derive(Clone)]
enum Sight {
    Still(Pixels),
    /// The script's own pixels: the next come without the page being drawn.
    Live(NativeSurface),
}

/// Where a picture goes once the next is there.
struct Spare(Arc<Mutex<Vec<Vec<u8>>>>);

impl PlaneRecycler for Spare {
    fn recycle(&self, [sheet, _]: [Vec<u8>; 2]) {
        let mut spare = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if spare.len() < 2 {
            spare.push(sheet);
        }
    }
}

fn live(image: &Image, live: &Live) -> NativeSurface {
    let surface = NativeSurface::new();
    let (own, spare, number) = (surface.clone(), Arc::new(Spare(live.spare.clone())), AtomicU64::new(0));
    let (width, height) = (image.width, image.height);
    live.show_on(Arc::new(move |sheet| {
        let planes = [sheet, Vec::new()];
        let frame = ByteFrame { width, height, format: Format::Bgra, color: ColorInfo::default(), planes };
        let number = number.fetch_add(1, Ordering::Relaxed) + 1;
        if let Err(error) = own.push_bytes_with_recycler(frame, number, spare.clone()) {
            tracing::warn!("a bitmap isn't shown: {error}");
        }
    }));
    surface
}

impl Shown {
    fn of(&self, image: &Arc<Image>, asset: impl Fn(&str) -> Option<Pixels>) -> Option<Sight> {
        let mut shown = self.0.borrow_mut();
        if let Some((_, sight)) = shown.get(&image.id) {
            return Some(sight.clone());
        }
        let sight = match &image.source {
            Source::Asset(name) => Sight::Still(asset(name)?),
            Source::Live(pixels) => Sight::Live(live(image, pixels)),
        };
        shown.retain(|_, (image, _)| image.strong_count() > 0);
        shown.insert(image.id, (Arc::downgrade(image), sight.clone()));
        Some(sight)
    }
}

pub struct Brush<'a> {
    pub shown: &'a Shown,
    pub asset: &'a dyn Fn(&str) -> Option<Pixels>,
}

impl Brush<'_> {
    /// Everything on a canvas this large, from the lowest up.
    pub fn draw(&self, picture: &Picture, room: (f32, f32)) -> Vec<El> {
        self.items(&picture.items, room, &mut MOST_DASHES.clone())
    }

    fn items(&self, items: &[Item], (width, height): (f32, f32), dashes: &mut usize) -> Vec<El> {
        let whole = |frame: El| frame.absolute(0.0, 0.0).size(width, height).inert();
        let mut drawn: Vec<El> = Vec::new();
        let mut shape = Shape::new();
        for item in items {
            let over = match item {
                Item::Fill { contours, even_odd, paint } => {
                    let (path, rule) = (path(contours), rule(*even_odd));
                    shape = match &paint.ink {
                        Ink::Gradient(gradient) => {
                            shape.fill_path_gradient_with(&path, rule, light(gradient, paint.alpha))
                        }
                        ink => shape.fill_path_with(&path, rule, solid(ink, paint.alpha)),
                    };
                    continue;
                }
                Item::Rect { rect, radius, paint } => {
                    shape = match &paint.ink {
                        Ink::Gradient(gradient) => {
                            shape.rounded_rect_gradient(*rect, *radius, light(gradient, paint.alpha))
                        }
                        ink => shape.rounded_rect(*rect, *radius, solid(ink, paint.alpha)),
                    };
                    continue;
                }
                Item::Stroke { contours, line, paint } => {
                    shape = contours.iter().fold(shape, |shape, contour| stroke(shape, contour, line, paint, dashes));
                    continue;
                }
                Item::Text(text) => written(text),
                Item::Image(image) => self.image(image),
                Item::Clip { contours, even_odd, rect, items } => {
                    let inner = self.items(items, (width, height), dashes);
                    Some(match rect {
                        Some([x, y, w, h]) => {
                            let inner = el().absolute(-x, -y).size(width, height).children(inner);
                            el().absolute(*x, *y).size(*w, *h).clip_soft(0.0).inert().child(inner)
                        }
                        None => {
                            let (path, keep) = (path(contours), rune::ClipOp::Intersect);
                            whole(el()).children(inner).clip_path_with(&path, rule(*even_odd), keep, true)
                        }
                    })
                }
            };
            if let Some(over) = over {
                if !shape.is_empty() {
                    drawn.push(whole(canvas(std::mem::take(&mut shape))));
                }
                drawn.push(over);
            }
        }
        if !shape.is_empty() {
            drawn.push(whole(canvas(shape)));
        }
        drawn.into_iter().enumerate().map(|(i, part)| part.key(format!("part{i}"))).collect()
    }

    fn image(&self, drawn: &Drawn) -> Option<El> {
        let sight = self.shown.of(&drawn.image, self.asset)?;
        let ([x, y, w, h], [sx, sy, sw, sh]) = (drawn.to, drawn.from);
        let (left, top, scale, turn) = way(&drawn.matrix, [x, y]);
        let (w, h) = (w * scale[0], h * scale[1]);
        if sw <= 0.0 || sh <= 0.0 || w <= 0.0 || h <= 0.0 {
            return None;
        }
        // All of it, so large and so far off that the part wanted is in the frame.
        let (across, down) = (w / sw, h / sh);
        let size = (drawn.image.width as f32 * across, drawn.image.height as f32 * down);
        let all = el().absolute(-sx * across, -sy * down).size(size.0, size.1);
        let all = match &sight {
            Sight::Still(pixels) => all.pixels_fit(pixels, SurfaceFit::Stretch),
            Sight::Live(surface) => all.native_surface(surface, SurfaceFit::Stretch),
        };
        let all = if drawn.smooth { all } else { all.image_filter(ImageFilter::Nearest) };
        let frame = el().absolute(left, top).size(w, h).clip_soft(0.0).origin(0.0, 0.0).rotate(turn);
        Some(frame.opacity(drawn.alpha).inert().child(all))
    }
}

/// Where a point goes, how much larger things are there, and how far turned. What
/// is slanted is drawn upright.
fn way([a, b, c, d, e, f]: &Matrix, [x, y]: [f32; 2]) -> (f32, f32, [f32; 2], f32) {
    (a * x + c * y + e, b * x + d * y + f, [a.hypot(*b), c.hypot(*d)], b.atan2(*a))
}

fn written(written: &Text) -> Option<El> {
    let (left, top, [_, scale], turn) = way(&written.matrix, written.at);
    let size = written.style.size * scale;
    if !(0.5..=2_000.0).contains(&size) {
        return None;
    }
    let paint = solid(&written.paint.ink, written.paint.alpha);
    let own = |at| fonts::get(at).map(|font| rune::Family::Named(font.family));
    let family = match written.style.letters {
        Letters::App => rune::Family::Sans,
        Letters::Mono => theme::kit().ty.mono.family,
        Letters::Own(at) => own(at).unwrap_or(rune::Family::Sans),
    };
    let style = TextStyle { family, line_height: written.size[1] * scale, ..TextStyle::new(size, 400.0) };
    let mut line = text(written.text.clone()).font(style).color(paint).shrink_by(0.0);
    if written.style.bold && !matches!(written.style.letters, Letters::Own(_)) {
        line = line.text_stroke(size / 48.0, paint);
    }
    if let Some(width) = written.outline {
        line = line.color(Color::TRANSPARENT).text_stroke(width * scale, paint);
    }
    Some(line.absolute(left, top).origin(0.0, 0.0).rotate(turn).inert())
}

fn rule(even_odd: bool) -> rune::FillRule {
    if even_odd { rune::FillRule::EvenOdd } else { rune::FillRule::NonZero }
}

fn path(contours: &[Contour]) -> rune::Path {
    contours.iter().fold(rune::Path::new(), |path, contour| path.polygon(contour.points.clone()))
}

fn solid(ink: &Ink, alpha: f32) -> Color {
    let color = match ink {
        Ink::Color(value) => Color::srgba(*value),
        Ink::Theme(token, alpha) => look::color(style::Color { base: style::Base::Token(*token), alpha: *alpha }),
        // A line or text has one colour: the one in the middle.
        Ink::Gradient(gradient) => light(gradient, 1.0).sample(0.5),
    };
    color.alpha(color.a * alpha)
}

fn light(gradient: &Gradient, alpha: f32) -> ShapeGradient {
    let stops: Vec<(f32, Color)> = gradient.stops.iter().map(|(at, ink)| (*at, solid(ink, alpha))).collect();
    let [x0, y0, a, b, c, d] = gradient.at;
    let light = if gradient.radial {
        let (inner, [x, y, outer]) = (a, [b, c, d]);
        let reach = outer.max(0.001);
        // rune's start from a point: what is within the inner circle is its colour.
        let stops: Vec<_> = stops.iter().map(|(at, paint)| ((inner + at * (outer - inner)) / reach, *paint)).collect();
        let light = ShapeGradient::radial([x, y], reach, stops);
        if (x0, y0) == (x, y) { light } else { light.with_focal([x0, y0]) }
    } else {
        ShapeGradient::linear([x0, y0], [a, b], stops)
    };
    light.transformed(gradient.matrix)
}

fn stroke(mut shape: Shape, contour: &Contour, line: &Line, paint: &Paint, dashes: &mut usize) -> Shape {
    let paint = solid(&paint.ink, paint.alpha);
    let (points, closed, cap) = (&contour.points, contour.closed, cap_of(line.cap));
    let period: f32 = line.dash.iter().sum();
    if line.dash.is_empty() || period <= 0.01 {
        // rune rounds every corner. A sharp one is that with a tip on it, which
        // would be seen on lines one can see through.
        if line.join == Join::Miter && paint.a >= 1.0 && line.width > 1.5 {
            shape = tips(shape, points, closed, line, paint);
        }
        return shape.stroke_with(points.clone(), closed, line.width, cap, paint);
    }
    let mut points = points.clone();
    if closed && let Some(first) = points.first().copied() {
        points.push(first);
    }
    let length: f32 = points.windows(2).map(|ends| (ends[1][0] - ends[0][0]).hypot(ends[1][1] - ends[0][1])).sum();
    let count = (length / period * line.dash.len() as f32) as usize + 1;
    if count > *dashes {
        return shape.stroke_with(points, false, line.width, cap, paint);
    }
    *dashes -= count;
    let mut at = -line.offset.rem_euclid(period);
    while at < length {
        for (i, part) in line.dash.iter().enumerate() {
            let (from, to) = (at.max(0.0), (at + part).min(length));
            if i % 2 == 0 && to > from {
                shape = shape.stroke_with(rune::shape::slice(&points, from, to), false, line.width, cap, paint);
            }
            at += part;
        }
    }
    shape
}

fn tips(mut shape: Shape, points: &[[f32; 2]], closed: bool, line: &Line, paint: Color) -> Shape {
    let count = points.len();
    if count < 3 {
        return shape;
    }
    let (from, to) = if closed { (0, count) } else { (1, count - 1) };
    for i in from..to {
        let ([px, py], [x, y], [nx, ny]) = (points[(i + count - 1) % count], points[i], points[(i + 1) % count]);
        let (before, after) = ((y - py).atan2(x - px), (ny - y).atan2(nx - x));
        let turn = (after - before + PI).rem_euclid(2.0 * PI) - PI;
        // Curves are many small turns: round is right there.
        if turn.abs() < 0.2 || (turn.abs() - PI).abs() < 0.01 {
            continue;
        }
        let far = 1.0 / (turn / 2.0).cos();
        if far > line.miter {
            continue;
        }
        // The outer side is the one turned away from.
        let (half, side) = (line.width / 2.0, if turn > 0.0 { -PI / 2.0 } else { PI / 2.0 });
        let at = |angle: f32, far: f32| [x + angle.cos() * half * far, y + angle.sin() * half * far];
        let tip = [at(before + side, 1.0), at(before + turn / 2.0 + side, far), at(after + side, 1.0), [x, y]];
        shape = shape.fill(tip.to_vec(), paint);
    }
    shape
}
