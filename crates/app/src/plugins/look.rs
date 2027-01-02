//! The styles of `view`, `text` and the like, as `sctoolbox_plugins::style`
//! read them, on the app's elements.

use super::draw::tone;
use rune::{
    Anim, AnimExt, Beat, Color, Cursor, Curve, Easing, El, Family, Gradient, GridTrack, LoopSpec, ScrollSpec, Sequence,
    Shadow, Shape, ShapeGradient, Spring, SurfaceFit, TextStyle, Transition, el, rich, text,
};
use sctoolbox_plugins::style::{
    self, Align, Base, Cells, Direction, Display, Fit, Justify, Length, Loop, Overflow, Paint, Presence, Style,
    TextAlign, Timing, Token, Track, Tracks,
};
use sctoolbox_ui::theme;
use std::collections::{HashMap, HashSet};
use std::f32::consts::PI;
use std::sync::{LazyLock, Mutex, PoisonError};

/// Distinct words (fonts, movements) rune keeps for as long as the program runs.
const MOST_KEPT: usize = 256;

pub fn color(color: style::Color) -> Color {
    let base = match color.base {
        Base::Rgba(value) => Color::srgba(value),
        Base::Token(token) => match token {
            Token::Ink => theme::ink(),
            Token::Muted => theme::muted(),
            Token::Faint => theme::faint(),
            Token::Accent => theme::accent(),
            Token::Good => tone("good"),
            Token::Caution => theme::caution(),
            Token::Bad => tone("bad"),
            Token::Card => theme::card(),
            Token::Popup => theme::popup(),
            Token::Line => theme::white(0.12),
            Token::Hover => theme::white(0.09),
            Token::OnAccent => Color::BLACK,
        },
    };
    base.alpha(base.a * color.alpha)
}

fn stops(stops: &style::Stops) -> Vec<(f32, Color)> {
    stops.iter().map(|(at, paint)| (*at, color(*paint))).collect()
}

/// What text takes over from what it is in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ink {
    color: Option<Paint>,
    size: Option<f32>,
    weight: Option<f32>,
    family: Option<&'static str>,
    italic: bool,
    line_height: Option<f32>,
    tracking: Option<f32>,
    align: Option<TextAlign>,
}

impl Ink {
    pub fn under(&self, style: &Style) -> Self {
        Self {
            color: style.color.clone().or_else(|| self.color.clone()),
            size: style.font_size.or(self.size),
            weight: style.font_weight.or(self.weight),
            family: style.font_family.as_deref().and_then(family).or(self.family),
            italic: style.italic.unwrap_or(self.italic),
            line_height: style.line_height.or(self.line_height),
            tracking: style.letter_spacing.or(self.tracking),
            align: style.text_align.or(self.align),
        }
    }

    pub fn size(&self) -> f32 {
        self.size.unwrap_or(theme::BODY.size)
    }

    pub fn color(&self) -> Color {
        match &self.color {
            Some(Paint::Color(paint)) => color(*paint),
            Some(Paint::Linear { stops, .. }) => {
                let (from, to) = (color(stops[0].1), color(stops[stops.len() - 1].1));
                from.mix(to, 0.5)
            }
            _ => theme::ink(),
        }
    }
}

/// A font's name for as long as the program runs. `mono` is the app's own.
fn family(name: &str) -> Option<&'static str> {
    static KEPT: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Mutex::default);
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(name) = kept.get(name) {
        return Some(name);
    }
    (kept.len() < MOST_KEPT).then(|| {
        let name: &'static str = Box::leak(name.to_string().into_boxed_str());
        kept.insert(name);
        name
    })
}

/// A part of a text with its own look.
pub struct Part {
    pub range: std::ops::Range<usize>,
    pub ink: Ink,
}

/// Text and nothing around it.
pub fn written(content: &str, parts: &[Part], ink: &Ink, own: Option<&Style>) -> El {
    let size = ink.size();
    let weight = ink.weight.unwrap_or(400.0);
    let family = match ink.family {
        Some("mono") => theme::kit().ty.mono.family,
        Some(name) => Family::Named(name),
        None => Family::Sans,
    };
    // The app's own font has one weight; heavier is drawn thicker, as
    // `widgets` does for all of its text.
    let drawn_bold = ink.family.is_none() && weight > 400.0;
    let base = TextStyle {
        size,
        weight: if drawn_bold { 400.0 } else { weight },
        family,
        line_height: size * ink.line_height.unwrap_or(1.43),
        tracking: ink.tracking.unwrap_or_default(),
        italic: ink.italic,
        ..TextStyle::new(size, 400.0)
    };
    let paint = ink.color();
    let mut drawn = if parts.is_empty() {
        text(content.to_string())
    } else {
        let spans = parts.iter().map(|part| {
            let mut span = rune::Span::new(part.range.start, part.range.end).color(part.ink.color());
            span.size = part.ink.size.filter(|own| *own != size);
            span.weight = part.ink.weight.filter(|own| *own != weight);
            span.mono = part.ink.family == Some("mono") && ink.family != Some("mono");
            span.italic = part.ink.italic && !ink.italic;
            span
        });
        rich(content.to_string(), spans.collect())
    };
    drawn = drawn.font(base).color(paint).wrap();
    if let Some(Paint::Linear { angle, stops: list }) = &ink.color {
        drawn = drawn.text_gradient(Gradient::linear_deg(*angle, stops(list)));
    }
    if drawn_bold {
        drawn = drawn.text_stroke(size / 48.0 * ((weight - 400.0) / 300.0).min(1.6), paint);
    }
    drawn = match ink.align {
        Some(TextAlign::Center) => drawn.align(rune::Align::Center),
        Some(TextAlign::End) => drawn.align(rune::Align::End),
        _ => drawn,
    };
    let Some(own) = own else { return drawn };
    match own.max_lines {
        Some(1) => drawn = drawn.truncate().help_when_truncated(content.to_string()),
        Some(lines) if lines > 1 => drawn = drawn.max_lines(lines),
        _ => {}
    }
    if own.decoration == Some(true) {
        drawn = drawn.strike(0, content.len(), None);
    }
    if let Some(shadow) = own.text_shadow {
        drawn = drawn.text_shadow(shadow.x, shadow.y, shadow.blur, color(shadow.color));
    }
    drawn
}

/// Whether there is something to draw around a text.
pub fn boxed(style: &Style) -> bool {
    style.background.is_some()
        || style.border_width.is_some()
        || style.border_color.is_some()
        || style.shadow.is_some()
        || style.backdrop_blur.is_some()
        || style.overflow.is_some()
        || !padding(style).iter().all(|side| *side == 0.0)
}

fn sides(all: Option<[f32; 4]>, each: [Option<f32>; 4]) -> [f32; 4] {
    let all = all.unwrap_or_default();
    std::array::from_fn(|i| each[i].unwrap_or(all[i]))
}

/// Top, right, bottom, left.
pub fn padding(style: &Style) -> [f32; 4] {
    sides(style.padding, [style.padding_top, style.padding_right, style.padding_bottom, style.padding_left])
}

/// Its place in what it is in.
pub fn placed(mut frame: El, style: &Style) -> El {
    type Set = (fn(El, f32) -> El, fn(El, f32) -> El);
    let sizes: [(Option<Length>, Set); 6] = [
        (style.width, (El::w, El::w_frac)),
        (style.height, (El::h, El::h_frac)),
        (style.min_width, (El::min_w, El::min_w_frac)),
        (style.min_height, (El::min_h, El::min_h_frac)),
        (style.max_width, (El::max_w, El::max_w_frac)),
        (style.max_height, (El::max_h, El::max_h_frac)),
    ];
    for (size, (points, share)) in sizes {
        frame = match size {
            Some(Length::Points(size)) => points(frame, size),
            Some(Length::Share(size)) => share(frame, size),
            None => frame,
        };
    }
    if let Some(ratio) = style.aspect {
        frame = frame.aspect_ratio(ratio);
    }
    let [top, right, bottom, left] =
        sides(style.margin, [style.margin_top, style.margin_right, style.margin_bottom, style.margin_left]);
    if [top, right, bottom, left] != [0.0; 4] {
        frame = frame.mt(top).mr(right).mb(bottom).ml(left);
    }
    if let Some(share) = style.flex.or(style.grow).filter(|share| *share > 0.0) {
        frame = frame.grow(share);
    }
    // What was given a size keeps it, unless told otherwise.
    let fixed = matches!((style.width, style.height), (Some(Length::Points(_)), Some(Length::Points(_))));
    match style.shrink {
        Some(share) => frame = frame.shrink_by(share),
        None if fixed => frame = frame.shrink_by(0.0),
        None => {}
    }
    frame = match style.basis {
        Some(Length::Points(basis)) => frame.flex_basis(basis),
        Some(Length::Share(basis)) => frame.flex_basis_frac(basis),
        None => frame,
    };
    frame = match style.align_self {
        Some(Align::Start) => frame.self_start(),
        Some(Align::Center) => frame.self_center(),
        Some(Align::End) => frame.self_end(),
        Some(Align::Stretch) => frame.self_stretch(),
        Some(Align::Baseline) => frame.self_baseline(),
        None => frame,
    };
    if style.absolute == Some(true) {
        let points = |edge: Option<Length>| match edge {
            Some(Length::Points(points)) => Some(points),
            _ => None,
        };
        frame = frame.pin(points(style.left), points(style.top), points(style.right), points(style.bottom));
        if let Some(Length::Share(share)) = style.left {
            frame = frame.left_frac(share);
        }
        if let Some(Length::Share(share)) = style.top {
            frame = frame.top_frac(share);
        }
        if let Some(Length::Share(share)) = style.right {
            frame = frame.right_frac(share);
        }
        if let Some(Length::Share(share)) = style.bottom {
            frame = frame.bottom_frac(share);
        }
    }
    match style.z_index {
        Some(order) => frame.paint_order(order),
        None => frame,
    }
}

/// How what is in it is laid out. `natural`: see `Draw`.
pub fn inside(mut frame: El, style: &Style, natural: bool) -> El {
    let [top, right, bottom, left] = padding(style);
    if [top, right, bottom, left] != [0.0; 4] {
        frame = frame.pt(top).pr(right).pb(bottom).pl(left);
    }
    let gap = style.gap.unwrap_or_default();
    let (rows, columns) = (style.row_gap.unwrap_or(gap), style.column_gap.unwrap_or(gap));
    if (rows, columns) != (0.0, 0.0) {
        frame = frame.gaps(rows, columns);
    }
    frame = match style.align_items {
        Some(Align::Start) => frame.items_start(),
        Some(Align::Center) => frame.items_center(),
        Some(Align::End) => frame.items_end(),
        Some(Align::Stretch) => frame.items_stretch(),
        Some(Align::Baseline) => frame.items_baseline(),
        None => frame,
    };
    frame = match style.justify {
        Some(Justify::Center) => frame.justify_center(),
        Some(Justify::End) => frame.justify_end(),
        Some(Justify::Between) => frame.justify_between(),
        Some(Justify::Around) => frame.justify_around(),
        Some(Justify::Evenly) => frame.justify_evenly(),
        Some(Justify::Start) | None => frame,
    };
    if style.wrap == Some(true) {
        frame = frame.flex_wrap();
    }
    if style.display == Some(Display::Grid) {
        match &style.columns {
            Some(Tracks::Least(least)) => frame = frame.auto_fit_columns(*least),
            Some(columns) => frame = frame.grid_columns(&tracks(columns)),
            None => frame = frame.grid_columns(&[GridTrack::new(0.0, 1.0)]),
        }
        if let Some(rows) = style.rows.as_ref().filter(|rows| !matches!(rows, Tracks::Least(_))) {
            frame = frame.grid_rows(&tracks(rows));
        }
    }
    let both = style.overflow.unwrap_or(Overflow::Visible);
    let y = style.overflow_y.unwrap_or(both);
    // Sideways only where that is said: what is in it would no longer be as
    // wide as it is.
    let sideways = if both == Overflow::Scroll { Overflow::Hidden } else { both };
    let x = style.overflow_x.unwrap_or(sideways);
    // A dialog that is as high as its page scrolls as a whole.
    let bounded = style.height.is_some() || style.max_height.is_some();
    let down = y == Overflow::Scroll && (!natural || bounded);
    match (x == Overflow::Scroll, down) {
        (true, true) => frame.scroll_xy(),
        (true, false) => frame.scroll_x(),
        (false, true) => frame.scroll(ScrollSpec::default()).min_h(0.0),
        (false, false) if x != Overflow::Visible || y != Overflow::Visible => match style.radius {
            Some(radii) => frame.clip_corners(radii),
            None => frame.clip_soft(0.0),
        },
        _ => frame,
    }
}

/// Whether what doesn't fit is scrolled to.
pub fn scrolls(style: &Style) -> bool {
    [style.overflow, style.overflow_x, style.overflow_y].contains(&Some(Overflow::Scroll))
}

pub fn is_row(style: Option<&Style>) -> bool {
    style.is_some_and(|style| style.direction == Some(Direction::Row))
}

fn tracks(tracks: &Tracks) -> Vec<GridTrack> {
    match tracks {
        Tracks::Equal(count) => vec![GridTrack::new(0.0, 1.0); *count],
        Tracks::Least(_) => Vec::new(),
        Tracks::Each(each) => each
            .iter()
            .map(|track| match *track {
                Track::Auto => GridTrack::auto(),
                Track::Points(points) => GridTrack::fixed(points),
                Track::Fraction { least, share } => GridTrack::new(least, share),
            })
            .collect(),
    }
}

/// Where the children of a grid go: first column, columns, first row, rows.
/// `None` when they just follow each other.
pub fn cells(columns: Option<&Tracks>, children: &[(Option<Cells>, Option<Cells>)]) -> Option<Vec<[usize; 4]>> {
    const MOST_ROWS: usize = 2_000;
    const MOST_PLACED: usize = 500;
    let columns = match columns {
        Some(Tracks::Equal(count)) => *count,
        Some(Tracks::Each(each)) => each.len(),
        Some(Tracks::Least(_)) => return None,
        None => 1,
    };
    if children.len() > MOST_PLACED || children.iter().all(|(column, row)| column.is_none() && row.is_none()) {
        return None;
    }
    let mut taken = HashSet::new();
    let mut next = (0, 0);
    let one = Cells { start: None, count: 1 };
    let mut places = Vec::with_capacity(children.len());
    for (column, row) in children {
        let (across, down) = (column.unwrap_or(one), row.unwrap_or(one));
        let wide = across.count.min(columns);
        let from = across.start.map(|start| start.min(columns - wide));
        let free = |taken: &HashSet<(usize, usize)>, x: usize, y: usize| {
            (y..y + down.count).all(|y| (x..x + wide).all(|x| !taken.contains(&(x, y))))
        };
        let (mut x, mut y) = (from.unwrap_or(0), down.start.unwrap_or(0));
        // One with both of them goes there, over another if it has to.
        if from.is_none() || down.start.is_none() {
            let own = from.is_some() || down.start.is_some();
            if !own {
                (x, y) = next;
            }
            while y < MOST_ROWS && !(x + wide <= columns && free(&taken, x, y)) {
                if from.is_some() || x + wide >= columns {
                    // A row that is given has no other.
                    if down.start.is_some() {
                        x = 0;
                        break;
                    }
                    y += 1;
                    x = from.unwrap_or(0);
                } else {
                    x += 1;
                }
            }
            if !own {
                next = (x, y);
            }
        }
        for y in y..y + down.count {
            taken.extend((x..x + wide).map(|x| (x, y)));
        }
        places.push([x, wide, y, down.count]);
    }
    Some(places)
}

/// What is seen of an element itself. `image` finds a picture of the package.
pub fn painted<'a>(mut frame: El, style: &Style, image: impl Fn(&str, f32) -> Option<&'a rune::Pixels>) -> El {
    let radii = style.radius;
    if let Some(radii) = radii {
        frame = frame.corners(radii);
    }
    for shadow in style.shadow.iter().flatten() {
        let style::Shadow { x, y, blur, spread, color: paint, inset } = *shadow;
        frame = frame.box_shadow(Shadow { x, y, blur, spread, color: color(paint), inset });
    }
    if let Some(blur) = style.backdrop_blur {
        frame = frame.backdrop_blur(blur);
    }
    // From the lowest up, as they are painted; CSS names the topmost first.
    let mut layers: Vec<&Paint> = style.background.iter().flatten().rev().collect();
    if let Some(Paint::Color(paint)) = layers.first() {
        frame = frame.fill(color(*paint));
        layers.remove(0);
    }
    // An element has one gradient of its own, which its changes move over to.
    if let [only @ (Paint::Linear { .. } | Paint::Conic { .. })] = layers[..] {
        frame = gradient(frame, only);
        layers.clear();
    }
    let edge = |frame: El| {
        let Some(widths) = style.border_width.or(style.border_color.as_ref().map(|_| [1.0; 4])) else { return frame };
        match &style.border_color {
            Some(Paint::Linear { angle, stops: list }) => {
                let width = widths.iter().copied().fold(0.0, f32::max);
                frame.border_linear_gradient(width, angle * PI / 180.0, stops(list))
            }
            Some(Paint::Color(paint)) => frame.border_sides(widths, color(*paint)),
            _ => frame.border_sides(widths, theme::white(0.12)),
        }
    };
    let Some(last) = layers.len().checked_sub(1) else { return edge(frame) };
    for (i, layer) in layers.into_iter().enumerate() {
        let sheet = el().key(format!("paint{i}")).pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)).inert().a11y_hidden();
        let sheet = if let Some(radii) = radii { sheet.corners(radii) } else { sheet };
        let sheet = match layer {
            Paint::Color(paint) => sheet.fill(color(*paint)),
            Paint::Linear { .. } | Paint::Conic { .. } => gradient(sheet, layer),
            Paint::Radial { center, radius, stops: list } => {
                let (center, radius, list, radii) = (*center, *radius, stops(list), radii.unwrap_or_default());
                sheet.shape_with(move |[w, h], _| {
                    let reach = radius * w.max(h);
                    let light = ShapeGradient::radial([center[0] * w, center[1] * h], reach, &list);
                    let most = w.min(h) / 2.0;
                    let radii = radii.map(|radius| radius.min(most));
                    Shape::new().rounded_rect_corners_gradient([0.0, 0.0, w, h], radii, light)
                })
            }
            Paint::Image { asset, fit, blur } => match image(asset, *blur) {
                Some(pixels) => sheet.pixels_fit(pixels, fitted(*fit)),
                None => sheet,
            },
        };
        frame = frame.child(if i == last { edge(sheet) } else { sheet });
    }
    frame
}

fn gradient(frame: El, paint: &Paint) -> El {
    match paint {
        Paint::Linear { angle, stops: list } => frame.linear_gradient(angle * PI / 180.0, stops(list)),
        Paint::Conic { center, from, stops: list } => frame.conic_gradient(*center, from * PI / 180.0, stops(list)),
        _ => frame,
    }
}

pub fn fitted(fit: Fit) -> SurfaceFit {
    match fit {
        Fit::Cover => SurfaceFit::Fill,
        Fit::Contain => SurfaceFit::Fit,
        Fit::Fill => SurfaceFit::Stretch,
    }
}

fn anim(timing: Timing) -> Anim {
    let curve = match timing.curve {
        style::Curve::Easing(easing) => Curve::tween(timing.duration, eased(easing)),
        style::Curve::Cubic([x1, y1, x2, y2]) => Curve::tween(timing.duration, Easing::cubic(x1, y1, x2, y2)),
        style::Curve::Spring(bounce) => Spring::new(timing.duration, bounce).into(),
    };
    if timing.duration == 0.0 { Anim::INSTANT } else { Anim::new(curve).delay(timing.delay) }
}

fn eased(easing: style::Easing) -> Easing {
    match easing {
        style::Easing::Linear => Easing::LINEAR,
        style::Easing::Ease => Easing::EASE,
        style::Easing::EaseIn => Easing::EASE_IN,
        style::Easing::EaseOut => Easing::EASE_OUT,
        style::Easing::EaseInOut => Easing::EASE_IN_OUT,
    }
}

/// Its transform, how see-through it is, and how all of it moves. `later`:
/// seconds after the first of its siblings.
pub fn moved(mut frame: El, style: &Style, later: f32) -> El {
    if let Some(opacity) = style.opacity {
        frame = frame.opacity(opacity);
    }
    if let Some(blur) = style.blur {
        frame = frame.blur(blur);
    }
    if let Some(way) = style.transform {
        frame = frame.offset(way.x, way.y).scale(way.scale).rotate(way.rotate * PI / 180.0);
        if (way.rotate_x, way.rotate_y) != (0.0, 0.0) {
            frame = frame.rotate_x(way.rotate_x * PI / 180.0).rotate_y(way.rotate_y * PI / 180.0);
        }
    }
    if let Some([x, y]) = style.origin {
        frame = frame.origin(x, y);
    }
    if let Some(distance) = style.perspective {
        frame = frame.perspective(distance);
    }
    if let Some(transition) = &style.transition {
        let all = transition.all;
        if let Some(timing) = transition.opacity.or(all) {
            frame = frame.opacity_motion(anim(timing));
        }
        if let Some(timing) = transition.transform.or(all) {
            let anim = anim(timing);
            frame = frame.offset_motion(anim).scale_motion(anim).rotate_motion(anim);
            frame = frame.rotate_x_motion(anim).rotate_y_motion(anim);
        }
        if let Some(timing) = transition.blur.or(all) {
            frame = frame.blur_motion(anim(timing));
        }
        if let Some(timing) = transition.layout.or(transition.color).or(all) {
            // Colours, sizes and places have one spring together: one that
            // takes as long.
            let bounce = if let style::Curve::Spring(bounce) = timing.curve { bounce } else { 0.0 };
            let spring = if timing.duration == 0.0 { Spring::NONE } else { Spring::new(timing.duration, bounce) };
            frame = frame.motion(spring).text_color_motion(anim(timing));
        }
    }
    frame = frame.transition(presence(style));
    if style.enter.is_some() || style.exit.is_some() {
        let way =
            |side: Option<Presence>| side.map_or(Anim::INSTANT, |side| anim(Timing { delay: 0.0, ..side.timing }));
        frame = frame.transition_motion(way(style.enter), way(style.exit));
        if let Some(enter) = style.enter {
            frame = frame.enter_delay(enter.timing.delay + later);
        }
        if let Some(exit) = style.exit {
            frame = frame.exit_delay(exit.timing.delay);
        }
    }
    if let Some(id) = &style.layout_id {
        frame = frame.matched(id.clone()).matched_in_place();
    }
    match style.repeat {
        Some(repeat) => looping(frame, repeat),
        None => frame,
    }
}

fn presence(style: &Style) -> Transition {
    let way = |side: Option<Presence>| {
        let Some(side) = side else { return Transition::none() };
        let mut way = Transition::offset(side.x, side.y);
        if side.scale != 1.0 {
            way = way.combined(Transition::scale(side.scale).allow_small_scale());
        }
        if side.blur > 0.0 {
            way = way.combined(Transition::blur(side.blur));
        }
        way.insertion.opacity = side.opacity;
        way.removal.opacity = side.opacity;
        way
    };
    Transition::asymmetric(way(style.enter), way(style.exit))
}

fn looping(frame: El, repeat: Loop) -> El {
    match repeat {
        Loop::Opacity { from, to, timing } => {
            frame.looping(LoopSpec::opacity(f64::from(timing.duration), f64::from(timing.delay), from, to))
        }
        Loop::Scale { from, to, timing } => {
            frame.looping(LoopSpec::scale(f64::from(timing.duration), f64::from(timing.delay), from, to))
        }
        Loop::Spin { seconds } => frame.looping(LoopSpec::rotation(f64::from(seconds))),
        Loop::Move { from, to, timing } => match swing(from, to, timing) {
            Some(swing) => frame.looping(LoopSpec::sequence(swing)),
            None => frame,
        },
    }
}

/// There and back. rune wants the steps for as long as the program runs: a
/// plugin has few.
fn swing(from: [f32; 2], to: [f32; 2], timing: Timing) -> Option<Sequence> {
    static KEPT: LazyLock<Mutex<HashMap<[u32; 5], Sequence>>> = LazyLock::new(Mutex::default);
    let seconds = timing.duration.max(0.1);
    let key = [from[0], from[1], to[0], to[1], seconds].map(f32::to_bits);
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(swing) = kept.get(&key) {
        return Some(*swing);
    }
    if kept.len() >= MOST_KEPT {
        return None;
    }
    let beat = |at: f32, [x, y]: [f32; 2]| Beat::new(f64::from(at)).translate(x, y);
    let beats: &'static [Beat] = Box::leak(Box::new([beat(0.0, from), beat(seconds / 2.0, to), beat(seconds, from)]));
    let swing = Sequence::new(beats).repeating();
    kept.insert(key, swing);
    Some(swing)
}

pub fn cursor(cursor: style::Cursor) -> Cursor {
    match cursor {
        style::Cursor::Default => Cursor::Default,
        style::Cursor::Pointer => Cursor::Pointer,
        style::Cursor::Text => Cursor::Text,
        style::Cursor::Grab => Cursor::Grab,
        style::Cursor::Grabbing => Cursor::Grabbing,
        style::Cursor::Move => Cursor::Move,
        style::Cursor::ColResize => Cursor::ResizeColumn,
        style::Cursor::RowResize => Cursor::ResizeRow,
        style::Cursor::Crosshair => Cursor::Crosshair,
        style::Cursor::NotAllowed => Cursor::NotAllowed,
    }
}

pub fn cap_of(cap: sctoolbox_plugins::canvas::Cap) -> rune::LineCap {
    use sctoolbox_plugins::canvas::Cap;
    match cap {
        Cap::Butt => rune::LineCap::Butt,
        Cap::Round => rune::LineCap::Round,
        Cap::Square => rune::LineCap::Square,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(start: Option<usize>, count: usize) -> Option<Cells> {
        Some(Cells { start, count })
    }

    #[test]
    fn grids_place_wide_children() {
        let three = Tracks::Equal(3);
        assert_eq!(cells(Some(&three), &[(None, None), (None, None)]), None);
        let places = cells(Some(&three), &[(cell(None, 2), None), (cell(None, 2), None), (None, None), (None, None)]);
        assert_eq!(places.unwrap(), [[0, 2, 0, 1], [0, 2, 1, 1], [2, 1, 1, 1], [0, 1, 2, 1]]);
        // A high one keeps what comes later out of its place.
        let places = cells(Some(&three), &[(cell(Some(1), 1), cell(Some(0), 2)), (cell(None, 3), None), (None, None)]);
        assert_eq!(places.unwrap(), [[1, 1, 0, 2], [0, 3, 2, 1], [0, 1, 3, 1]]);
        // Wider than all there is, and far out.
        let places =
            cells(Some(&Tracks::Equal(2)), &[(cell(Some(9), 9), None), (cell(Some(1), 1), cell(Some(49), 50))]);
        assert_eq!(places.unwrap(), [[0, 2, 0, 1], [1, 1, 49, 50]]);
    }
}
