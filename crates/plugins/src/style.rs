//! The look of `view`, `text` and the like: an object in CSS's words, read into
//! plain values for the app to draw. It comes from a plugin: what isn't known or
//! makes no sense is left out and named in a warning, and everything that costs
//! something has a limit.

use serde_json::{Map, Value as Json};
use std::str::FromStr;

pub type Props = Map<String, Json>;

/// What a style can be for while something is true of its element.
pub const STATES: [&str; 6] = ["parentHover", "hover", "selected", "focus", "pressed", "disabled"];

const FAR: f32 = 20_000.0;
const MAX_BLUR: f32 = 64.0;
const MAX_STOPS: usize = 16;
const MAX_LAYERS: usize = 6;
const MAX_SECONDS: f32 = 60.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Points(f32),
    /// Of the parent's: 1 is all of it.
    Share(f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub base: Base,
    pub alpha: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Base {
    /// `0xRRGGBBAA`.
    Rgba(u32),
    Token(Token),
}

macro_rules! words {
    ($(#[$about:meta])* $name:ident { $($item:ident = $word:literal),+ $(,)? }) => {
        $(#[$about])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name { $($item),+ }

        impl $name {
            const WORDS: &'static [&'static str] = &[$($word),+];
        }

        impl FromStr for $name {
            type Err = String;
            fn from_str(word: &str) -> Result<Self, String> {
                match word {
                    $($word => Ok(Self::$item),)+
                    _ => Err(format!("{word:?} is none of {}", Self::WORDS.join(", "))),
                }
            }
        }
    };
}

words! {
    /// A colour of the app's theme.
    Token {
        Ink = "ink", Muted = "muted", Faint = "faint", Accent = "accent", Good = "good", Caution = "caution",
        Bad = "bad", Card = "card", Popup = "popup", Line = "line", Hover = "hover", OnAccent = "onAccent",
    }
}
words! { Display { Flex = "flex", Grid = "grid", None = "none" } }
words! { Direction { Row = "row", Column = "column" } }
words! { Align { Start = "start", Center = "center", End = "end", Stretch = "stretch", Baseline = "baseline" } }
words! {
    Justify {
        Start = "start", Center = "center", End = "end", Between = "space-between", Around = "space-around",
        Evenly = "space-evenly",
    }
}
words! { Overflow { Visible = "visible", Hidden = "hidden", Scroll = "scroll" } }
words! { TextAlign { Start = "start", Center = "center", End = "end", Justify = "justify" } }
words! { Fit { Cover = "cover", Contain = "contain", Fill = "fill" } }
words! { Cursor { Default = "default", Pointer = "pointer", Text = "text", Grab = "grab", Grabbing = "grabbing", Move = "move", ColResize = "col-resize", RowResize = "row-resize", Crosshair = "crosshair", NotAllowed = "not-allowed" } }
words! { Easing { Linear = "linear", Ease = "ease", EaseIn = "ease-in", EaseOut = "ease-out", EaseInOut = "ease-in-out" } }

#[derive(Clone, Debug, PartialEq)]
pub enum Paint {
    Color(Color),
    Linear {
        angle: f32,
        stops: Stops,
    },
    Radial {
        center: [f32; 2],
        radius: f32,
        stops: Stops,
    },
    Conic {
        center: [f32; 2],
        from: f32,
        stops: Stops,
    },
    /// A picture of the package, or from the net.
    Image {
        asset: String,
        fit: Fit,
        /// How far out of focus, as a share of its height.
        blur: f32,
    },
}

pub type Stops = Vec<(f32, Color)>;

#[derive(Clone, Debug, PartialEq)]
pub enum Tracks {
    /// So many of the same width.
    Equal(usize),
    /// As many as fit with this width.
    Least(f32),
    Each(Vec<Track>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Track {
    Auto,
    Points(f32),
    /// At least so many points, then a share of the rest.
    Fraction {
        least: f32,
        share: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shadow {
    pub x: f32,
    pub y: f32,
    pub blur: f32,
    pub spread: f32,
    pub color: Color,
    pub inset: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    /// In degrees, as the two below.
    pub rotate: f32,
    pub rotate_x: f32,
    pub rotate_y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Timing {
    /// In seconds, as everything here.
    pub duration: f32,
    pub delay: f32,
    pub curve: Curve,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Curve {
    Easing(Easing),
    Cubic([f32; 4]),
    /// How far it swings over: 0 not at all, 1 for ever.
    Spring(f32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Transition {
    pub all: Option<Timing>,
    pub opacity: Option<Timing>,
    pub transform: Option<Timing>,
    pub color: Option<Timing>,
    /// Sizes and places.
    pub layout: Option<Timing>,
    pub blur: Option<Timing>,
}

/// How an element looks before it came or after it went.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Presence {
    pub opacity: f32,
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub blur: f32,
    pub timing: Timing,
}

/// Back and forth, or round and round, for as long as it is there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Loop {
    Opacity { from: f32, to: f32, timing: Timing },
    Scale { from: f32, to: f32, timing: Timing },
    Move { from: [f32; 2], to: [f32; 2], timing: Timing },
    Spin { seconds: f32 },
}

macro_rules! style {
    ($($name:ident: $kind:ty = $word:literal => $read:expr;)+) => {
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct Style { $(pub $name: Option<$kind>,)+ }

        impl Style {
            /// Every name a style may have.
            pub const NAMES: &'static [&'static str] = &[$($word),+];

            /// Only what is fine; the rest is named in `wrong`.
            pub fn read(from: &Props, wrong: &mut Vec<String>) -> Self {
                let mut style = Self::default();
                for (name, value) in from {
                    match name.as_str() {
                        $($word => match $read(value) {
                            Ok(value) => style.$name = Some(value),
                            Err(error) => wrong.push(format!("{name}: {error}")),
                        },)+
                        name if STATES.contains(&name) => {
                            if !value.is_object() {
                                wrong.push(format!("{name}: a style is needed"));
                            }
                        }
                        _ => wrong.push(unknown(name)),
                    }
                }
                style
            }
        }
    };
}

style! {
    display: Display = "display" => word;
    direction: Direction = "flexDirection" => word;
    wrap: bool = "flexWrap" => |value: &Json| word_of(value, &["nowrap", "wrap"]).map(|at| at == 1);
    align_items: Align = "alignItems" => word;
    align_self: Align = "alignSelf" => word;
    justify: Justify = "justifyContent" => word;
    flex: f32 = "flex" => |value| number(value, 0.0, 1_000.0);
    grow: f32 = "flexGrow" => |value| number(value, 0.0, 1_000.0);
    shrink: f32 = "flexShrink" => |value| number(value, 0.0, 1_000.0);
    basis: Length = "flexBasis" => size;
    gap: f32 = "gap" => |value| number(value, 0.0, FAR);
    row_gap: f32 = "rowGap" => |value| number(value, 0.0, FAR);
    column_gap: f32 = "columnGap" => |value| number(value, 0.0, FAR);
    columns: Tracks = "gridTemplateColumns" => tracks;
    rows: Tracks = "gridTemplateRows" => tracks;
    column: Cells = "gridColumn" => cells;
    row: Cells = "gridRow" => cells;
    width: Length = "width" => size;
    height: Length = "height" => size;
    min_width: Length = "minWidth" => size;
    min_height: Length = "minHeight" => size;
    max_width: Length = "maxWidth" => size;
    max_height: Length = "maxHeight" => size;
    aspect: f32 = "aspectRatio" => |value| number(value, 0.001, 1_000.0);
    padding: [f32; 4] = "padding" => |value| sides(value, 0.0);
    padding_top: f32 = "paddingTop" => |value| number(value, 0.0, FAR);
    padding_right: f32 = "paddingRight" => |value| number(value, 0.0, FAR);
    padding_bottom: f32 = "paddingBottom" => |value| number(value, 0.0, FAR);
    padding_left: f32 = "paddingLeft" => |value| number(value, 0.0, FAR);
    margin: [f32; 4] = "margin" => |value| sides(value, -FAR);
    margin_top: f32 = "marginTop" => |value| number(value, -FAR, FAR);
    margin_right: f32 = "marginRight" => |value| number(value, -FAR, FAR);
    margin_bottom: f32 = "marginBottom" => |value| number(value, -FAR, FAR);
    margin_left: f32 = "marginLeft" => |value| number(value, -FAR, FAR);
    absolute: bool = "position" => |value: &Json| word_of(value, &["relative", "absolute"]).map(|at| at == 1);
    top: Length = "top" => length;
    right: Length = "right" => length;
    bottom: Length = "bottom" => length;
    left: Length = "left" => length;
    z_index: i16 = "zIndex" => |value| number(value, -1_000.0, 1_000.0).map(|order| order as i16);
    overflow: Overflow = "overflow" => word;
    overflow_x: Overflow = "overflowX" => word;
    overflow_y: Overflow = "overflowY" => word;
    background: Vec<Paint> = "background" => paints;
    border_width: [f32; 4] = "borderWidth" => |value| sides(value, 0.0);
    border_color: Paint = "borderColor" => paint;
    radius: [f32; 4] = "borderRadius" => |value| sides(value, 0.0);
    shadow: Vec<Shadow> = "boxShadow" => shadows;
    opacity: f32 = "opacity" => |value| number(value, 0.0, 1.0);
    blur: f32 = "blur" => |value| number(value, 0.0, MAX_BLUR);
    backdrop_blur: f32 = "backdropBlur" => |value| number(value, 0.0, MAX_BLUR);
    transform: Transform = "transform" => transform;
    origin: [f32; 2] = "transformOrigin" => pair;
    perspective: f32 = "perspective" => |value| number(value, 1.0, FAR);
    cursor: Cursor = "cursor" => word;
    color: Paint = "color" => text_paint;
    font_size: f32 = "fontSize" => |value| number(value, 1.0, 1_000.0);
    font_weight: f32 = "fontWeight" => weight;
    font_family: String = "fontFamily" => |value: &Json| text(value, 80);
    italic: bool = "fontStyle" => |value: &Json| word_of(value, &["normal", "italic"]).map(|at| at == 1);
    line_height: f32 = "lineHeight" => |value| number(value, 0.5, 10.0);
    letter_spacing: f32 = "letterSpacing" => |value| number(value, -20.0, 100.0);
    text_align: TextAlign = "textAlign" => word;
    decoration: bool = "textDecoration" => |value: &Json| word_of(value, &["none", "line-through"]).map(|at| at == 1);
    text_shadow: Shadow = "textShadow" => shadow;
    max_lines: usize = "maxLines" => |value| number(value, 0.0, 1_000.0).map(|lines| lines as usize);
    fit: Fit = "objectFit" => word;
    transition: Transition = "transition" => transition;
    enter: Presence = "enter" => presence;
    exit: Presence = "exit" => presence;
    stagger: f32 = "stagger" => |value| number(value, 0.0, 2.0);
    repeat: Loop = "loop" => looping;
    layout_id: String = "layoutId" => |value: &Json| text(value, 80);
}

/// Where a child of a grid goes: its first column or row, from 0, and how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cells {
    pub start: Option<usize>,
    pub count: usize,
}

/// `over` where `from` and a state's style say different things.
pub fn merged<'a>(from: &Props, over: impl Iterator<Item = &'a Props>) -> Props {
    let mut all = from.clone();
    for style in over {
        all.extend(style.iter().map(|(name, value)| (name.clone(), value.clone())));
    }
    all
}

fn unknown(name: &str) -> String {
    let close = Style::NAMES.iter().chain(&STATES).map(|known| (distance(name, known), known)).min();
    match close {
        Some((far, known)) if far <= 3 => format!("there is no style {name:?}; {known:?} was meant?"),
        _ => format!("there is no style {name:?}"),
    }
}

/// How many letters to change.
fn distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() > 40 {
        return usize::MAX;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let change = corner + usize::from(!x.eq_ignore_ascii_case(y));
            let least = change.min(row[j] + 1).min(row[j + 1] + 1);
            corner = std::mem::replace(&mut row[j + 1], least);
        }
    }
    row[b.len()]
}

fn number(value: &Json, least: f32, most: f32) -> Result<f32, String> {
    let number = value.as_f64().ok_or_else(|| format!("{} is no number", short(value)))? as f32;
    if number.is_finite() { Ok(number.clamp(least, most)) } else { Err("the number is too large".into()) }
}

fn short(value: &Json) -> String {
    value.to_string().chars().take(40).collect()
}

fn word<T: FromStr<Err = String>>(value: &Json) -> Result<T, String> {
    value.as_str().ok_or_else(|| format!("{} is no word", short(value)))?.parse()
}

fn word_of(value: &Json, words: &[&str]) -> Result<usize, String> {
    let found = value.as_str().and_then(|word| words.iter().position(|known| *known == word));
    found.ok_or_else(|| format!("{} is none of {}", short(value), words.join(", ")))
}

fn text(value: &Json, most: usize) -> Result<String, String> {
    let text = value.as_str().filter(|text| text.len() <= most);
    text.map(str::to_string).ok_or_else(|| format!("{} is no short text", short(value)))
}

fn length(value: &Json) -> Result<Length, String> {
    let Some(share) = value.as_str() else { return number(value, -FAR, FAR).map(Length::Points) };
    let share = share.strip_suffix('%').and_then(|share| share.parse::<f32>().ok()).filter(|share| share.is_finite());
    let share = share.ok_or_else(|| format!("{} is neither a number nor a percentage", short(value)))?;
    Ok(Length::Share((share / 100.0).clamp(-100.0, 100.0)))
}

fn size(value: &Json) -> Result<Length, String> {
    Ok(match length(value)? {
        Length::Points(points) => Length::Points(points.max(0.0)),
        Length::Share(share) => Length::Share(share.max(0.0)),
    })
}

/// One for all, `[vertical, horizontal]`, or `[top, right, bottom, left]`.
fn sides(value: &Json, least: f32) -> Result<[f32; 4], String> {
    let Some(list) = value.as_array() else { return number(value, least, FAR).map(|all| [all; 4]) };
    let list = list.iter().map(|side| number(side, least, FAR)).collect::<Result<Vec<_>, _>>()?;
    match list[..] {
        [y, x] => Ok([y, x, y, x]),
        [top, right, bottom, left] => Ok([top, right, bottom, left]),
        _ => Err("one number, two or four are needed".into()),
    }
}

fn pair(value: &Json) -> Result<[f32; 2], String> {
    match value.as_array().map(Vec::as_slice) {
        Some([x, y]) => Ok([number(x, -FAR, FAR)?, number(y, -FAR, FAR)?]),
        _ => Err("two numbers are needed".into()),
    }
}

fn weight(value: &Json) -> Result<f32, String> {
    match value.as_str() {
        Some("normal") => Ok(400.0),
        Some("bold") => Ok(700.0),
        Some(other) => Err(format!("{other:?} is neither normal nor bold nor a number")),
        None => number(value, 100.0, 900.0),
    }
}

/// `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb(r, g, b, a)`, a few names, or
/// `$token`; the last with `/0.5` for how much of it is seen.
pub fn color(value: &Json) -> Result<Color, String> {
    let bad = || format!("{} is no colour", short(value));
    let word = value.as_str().ok_or_else(bad)?.trim();
    if let Some(token) = word.strip_prefix('$') {
        let (token, alpha) = token.split_once('/').unwrap_or((token, "1"));
        let alpha = alpha.parse::<f32>().ok().filter(|alpha| alpha.is_finite()).ok_or_else(bad)?;
        return Ok(Color { base: Base::Token(token.parse()?), alpha: alpha.clamp(0.0, 1.0) });
    }
    let rgba = match word {
        "transparent" => 0,
        "white" => 0xFFFF_FFFF,
        "black" => 0xFF,
        _ if word.starts_with('#') && word.is_ascii() => {
            let hex = &word[1..];
            let long = match hex.len() {
                3 | 4 => hex.chars().flat_map(|digit| [digit, digit]).collect(),
                6 | 8 => hex.to_string(),
                _ => return Err(bad()),
            };
            let value = u32::from_str_radix(&long, 16).map_err(|_| bad())?;
            if long.len() == 6 { value << 8 | 0xFF } else { value }
        }
        _ => {
            let inner =
                word.strip_prefix("rgba(").or(word.strip_prefix("rgb(")).and_then(|rest| rest.strip_suffix(')'));
            let parts = inner.ok_or_else(bad)?.split([',', ' ', '/']).filter(|part| !part.is_empty());
            let parts = parts.map(str::parse::<f32>).collect::<Result<Vec<_>, _>>().map_err(|_| bad())?;
            let (r, g, b, a) = match parts[..] {
                [r, g, b] => (r, g, b, 1.0),
                [r, g, b, a] => (r, g, b, a),
                _ => return Err(bad()),
            };
            [r, g, b, a * 255.0].iter().fold(0, |all, part| all << 8 | part.round().clamp(0.0, 255.0) as u32)
        }
    };
    Ok(Color { base: Base::Rgba(rgba), alpha: 1.0 })
}

fn stops(value: &Json) -> Result<Stops, String> {
    let list = value.as_array().filter(|list| (2..=MAX_STOPS).contains(&list.len()));
    let list = list.ok_or_else(|| format!("a gradient has 2 to {MAX_STOPS} colours"))?;
    let last = (list.len() - 1) as f32;
    let mut stops = Vec::with_capacity(list.len());
    for (i, stop) in list.iter().enumerate() {
        stops.push(match stop.as_array().map(Vec::as_slice) {
            Some([paint, at]) => (number(at, 0.0, 1.0)?, color(paint)?),
            Some(_) => return Err("a stop is a colour or [colour, place]".into()),
            None => (i as f32 / last, color(stop)?),
        });
    }
    stops.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(stops)
}

fn paint(value: &Json) -> Result<Paint, String> {
    let Some(object) = value.as_object() else { return color(value).map(Paint::Color) };
    let center = || object.get("center").map_or(Ok([0.5, 0.5]), pair);
    let all = |name: &str, usual: f32, least: f32, most: f32| {
        object.get(name).map_or(Ok(usual), |value| number(value, least, most))
    };
    Ok(match value["type"].as_str() {
        Some("linear") => {
            Paint::Linear { angle: all("angle", 180.0, -3600.0, 3600.0)?, stops: stops(&value["stops"])? }
        }
        Some("radial") => Paint::Radial {
            center: center()?,
            radius: all("radius", 0.5, 0.001, 20.0)?,
            stops: stops(&value["stops"])?,
        },
        Some("conic") => {
            Paint::Conic { center: center()?, from: all("from", 0.0, -3600.0, 3600.0)?, stops: stops(&value["stops"])? }
        }
        Some("image") => {
            let blur = object.get("blur").map_or(Ok(0.0), |blur| number(blur, 0.0, 0.5))?;
            let fit = object.get("fit").map_or(Ok(Fit::Cover), word)?;
            Paint::Image { asset: text(&value["asset"], 2048)?, fit, blur }
        }
        _ => return Err("a paint is a colour, linear(), radial(), conic() or picture()".into()),
    })
}

fn paints(value: &Json) -> Result<Vec<Paint>, String> {
    let Some(list) = value.as_array() else { return paint(value).map(|paint| vec![paint]) };
    if list.len() > MAX_LAYERS {
        return Err(format!("{MAX_LAYERS} layers at most"));
    }
    list.iter().map(paint).collect()
}

fn text_paint(value: &Json) -> Result<Paint, String> {
    match paint(value)? {
        paint @ (Paint::Color(_) | Paint::Linear { .. }) => Ok(paint),
        _ => Err("a text is painted with a colour or linear()".into()),
    }
}

fn shadow(value: &Json) -> Result<Shadow, String> {
    let object = value.as_object().ok_or_else(|| format!("{} is no shadow", short(value)))?;
    let part = |name: &str, least: f32| object.get(name).map_or(Ok(0.0), |value| number(value, least, 200.0));
    let color = object.get("color").map_or(Ok(Color { base: Base::Rgba(0xFF), alpha: 0.4 }), color)?;
    let inset = value["inset"].as_bool().unwrap_or_default();
    let (blur, spread) = (part("blur", 0.0)?, part("spread", -200.0)?);
    Ok(Shadow { x: part("x", -200.0)?, y: part("y", -200.0)?, blur, spread, color, inset })
}

fn shadows(value: &Json) -> Result<Vec<Shadow>, String> {
    let Some(list) = value.as_array() else { return shadow(value).map(|shadow| vec![shadow]) };
    if list.len() > MAX_LAYERS {
        return Err(format!("{MAX_LAYERS} shadows at most"));
    }
    list.iter().map(shadow).collect()
}

fn tracks(value: &Json) -> Result<Tracks, String> {
    if let Some(list) = value.as_array() {
        if list.is_empty() || list.len() > 50 {
            return Err("1 to 50 tracks".into());
        }
        return list.iter().map(track).collect::<Result<_, _>>().map(Tracks::Each);
    }
    if value.is_object() {
        return number(&value["min"], 20.0, FAR).map(Tracks::Least);
    }
    number(value, 1.0, 50.0).map(|count| Tracks::Equal(count as usize))
}

fn track(value: &Json) -> Result<Track, String> {
    let fraction = |value: &Json| {
        let share = value.as_str()?.strip_suffix("fr")?.parse::<f32>().ok()?;
        share.is_finite().then(|| share.clamp(0.0, 1_000.0))
    };
    if value == "auto" {
        return Ok(Track::Auto);
    }
    if let Some(share) = fraction(value) {
        return Ok(Track::Fraction { least: 0.0, share });
    }
    if value.is_object() {
        let share = fraction(&value["max"]).ok_or("the max of a track is a number of fr")?;
        return Ok(Track::Fraction { least: number(&value["min"], 0.0, FAR)?, share });
    }
    if value.is_string() {
        return Err("a track is a number, \"auto\", \"1fr\" or { min, max }".into());
    }
    number(value, 0.0, FAR).map(Track::Points)
}

fn cells(value: &Json) -> Result<Cells, String> {
    let whole = |value: &Json, least: f32| number(value, least, 50.0).map(|number| number as usize);
    match value.as_array().map(Vec::as_slice) {
        Some([start, count]) => Ok(Cells { start: Some(whole(start, 0.0)?), count: whole(count, 1.0)? }),
        Some(_) => Err("how many cells, or [first, how many]".into()),
        None => Ok(Cells { start: None, count: whole(value, 1.0)? }),
    }
}

fn known(object: &Props, names: &[&str]) -> Result<(), String> {
    match object.keys().find(|name| !names.contains(&name.as_str())) {
        Some(name) => Err(format!("there is no {name:?} here, only {}", names.join(", "))),
        None => Ok(()),
    }
}

fn transform(value: &Json) -> Result<Transform, String> {
    let object = value.as_object().ok_or_else(|| format!("{} is no transform", short(value)))?;
    known(object, &["x", "y", "scale", "rotate", "rotateX", "rotateY"])?;
    let part = |name: &str, usual: f32, least: f32, most: f32| {
        object.get(name).map_or(Ok(usual), |value| number(value, least, most))
    };
    Ok(Transform {
        x: part("x", 0.0, -FAR, FAR)?,
        y: part("y", 0.0, -FAR, FAR)?,
        scale: part("scale", 1.0, 0.0, 20.0)?,
        rotate: part("rotate", 0.0, -36_000.0, 36_000.0)?,
        rotate_x: part("rotateX", 0.0, -36_000.0, 36_000.0)?,
        rotate_y: part("rotateY", 0.0, -36_000.0, 36_000.0)?,
    })
}

const TIMING: [&str; 4] = ["duration", "delay", "easing", "spring"];

fn timing(value: &Json, usual: f32) -> Result<Timing, String> {
    if value.is_number() {
        let duration = number(value, 0.0, MAX_SECONDS)?;
        return Ok(Timing { duration, delay: 0.0, curve: Curve::Easing(Easing::EaseOut) });
    }
    let object = value.as_object().ok_or_else(|| format!("{} is no timing", short(value)))?;
    let part = |name: &str, usual: f32| object.get(name).map_or(Ok(usual), |value| number(value, 0.0, MAX_SECONDS));
    let curve = match (object.get("spring"), object.get("easing")) {
        (Some(bounce), _) => Curve::Spring(number(bounce, 0.0, 0.9)?),
        (None, Some(Json::Array(points))) => {
            let points = points.iter().map(|point| number(point, -5.0, 5.0)).collect::<Result<Vec<_>, _>>()?;
            let [x1, y1, x2, y2] = points[..] else { return Err("an easing is a word or four numbers".into()) };
            Curve::Cubic([x1.clamp(0.0, 1.0), y1, x2.clamp(0.0, 1.0), y2])
        }
        (None, Some(easing)) => Curve::Easing(word(easing)?),
        (None, None) => Curve::Easing(Easing::EaseOut),
    };
    Ok(Timing { duration: part("duration", usual)?, delay: part("delay", 0.0)?, curve })
}

fn transition(value: &Json) -> Result<Transition, String> {
    const PARTS: [&str; 6] = ["all", "opacity", "transform", "color", "layout", "blur"];
    let parts = value.as_object().filter(|object| object.keys().any(|name| PARTS.contains(&name.as_str())));
    let Some(parts) = parts else {
        value.as_object().map_or(Ok(()), |object| known(object, &TIMING))?;
        return Ok(Transition { all: Some(timing(value, 0.2)?), ..Transition::default() });
    };
    known(parts, &PARTS)?;
    let part = |name: &str| parts.get(name).map(|value| timing(value, 0.2)).transpose();
    Ok(Transition {
        all: part("all")?,
        opacity: part("opacity")?,
        transform: part("transform")?,
        color: part("color")?,
        layout: part("layout")?,
        blur: part("blur")?,
    })
}

fn presence(value: &Json) -> Result<Presence, String> {
    let object = value.as_object().ok_or_else(|| format!("{} is no start or end", short(value)))?;
    known(object, &[&["opacity", "x", "y", "scale", "blur"][..], &TIMING[..]].concat())?;
    let part = |name: &str, usual: f32, least: f32, most: f32| {
        object.get(name).map_or(Ok(usual), |value| number(value, least, most))
    };
    Ok(Presence {
        opacity: part("opacity", 1.0, 0.0, 1.0)?,
        x: part("x", 0.0, -2_000.0, 2_000.0)?,
        y: part("y", 0.0, -2_000.0, 2_000.0)?,
        scale: part("scale", 1.0, 0.0, 5.0)?,
        blur: part("blur", 0.0, 0.0, MAX_BLUR)?,
        timing: timing(value, 0.3)?,
    })
}

fn looping(value: &Json) -> Result<Loop, String> {
    let object = value.as_object().ok_or_else(|| format!("{} is no loop", short(value)))?;
    known(object, &[&["opacity", "scale", "move", "spin"][..], &TIMING[..]].concat())?;
    let timing = timing(value, 1.0)?;
    let timing = Timing { duration: timing.duration.max(0.1), ..timing };
    if let Some(range) = object.get("opacity") {
        let [from, to] = pair(range)?.map(|share| share.clamp(0.0, 1.0));
        return Ok(Loop::Opacity { from, to, timing });
    }
    if let Some(range) = object.get("scale") {
        let [from, to] = pair(range)?.map(|scale| scale.clamp(0.0, 5.0));
        return Ok(Loop::Scale { from, to, timing });
    }
    if let Some(ends) = object.get("move") {
        let Some([from, to]) = ends.as_array().map(Vec::as_slice) else {
            return Err("move is [[x, y], [x, y]]".into());
        };
        return Ok(Loop::Move { from: pair(from)?, to: pair(to)?, timing });
    }
    if value["spin"] == true {
        return Ok(Loop::Spin { seconds: timing.duration });
    }
    Err("a loop has opacity, scale, move or spin".into())
}
