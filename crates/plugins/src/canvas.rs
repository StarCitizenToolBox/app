//! What a script draws on a canvas: `canvas.js` writes commands into one
//! buffer, which is read here on the script's own thread. The outcome is a
//! list of finished shapes in the canvas's points, which the app only has to
//! hand to the graphics card. The buffer comes from a plugin: every number in
//! it is checked, and everything that costs something has a limit.

use crate::fonts;
use crate::session::lock;
use crate::style::Token;
use serde_json::Value as Json;
use std::collections::HashMap;
use std::f32::consts::{PI, TAU};
use std::mem::take;
use std::sync::{Arc, Mutex};
use ttf_parser::Face;

/// Of one picture.
const MAX_ITEMS: usize = 50_000;
/// Shapes and points on all canvases of a page.
pub const MAX_SIZE: usize = 4_000_000;
const MAX_POINTS: usize = 500_000;
/// Texts, images, and changes between them and shapes: each is an element of
/// the app's.
const MAX_LAYERS: usize = 4_000;
const MAX_CLIPS: usize = 64;
const MAX_TEXT: usize = 1_000;
const MAX_STOPS: usize = 64;
/// Of one page.
const MAX_IMAGES: usize = 256;
const MAX_PIXELS: usize = 32 << 20;
/// Of one image: what the app reads of a picture from a package.
pub const IMAGE_SIDE: u32 = 4096;
pub const IMAGE_PIXELS: u32 = 8 << 20;
const MAX_PATHS: usize = 20_000;
const MAX_PATH_WORDS: usize = 4 << 20;
/// Points further out than this are moved here.
const FAR: f32 = 100_000.0;
/// How far a curve's pieces may be from it, in points.
const NEAR: f32 = 0.1;

pub type Point = [f32; 2];
/// `a b c d e f`, as `setTransform` takes them.
pub type Matrix = [f32; 6];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Picture {
    pub items: Vec<Item>,
    /// How many shapes and points it has.
    pub size: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Fill {
        contours: Vec<Contour>,
        even_odd: bool,
        paint: Paint,
    },
    /// `[x, y, width, height]` with round corners, the most there is of.
    Rect {
        rect: [f32; 4],
        radius: f32,
        paint: Paint,
    },
    Stroke {
        contours: Vec<Contour>,
        line: Arc<Line>,
        paint: Paint,
    },
    Text(Box<Text>),
    Image(Box<Drawn>),
    /// What is inside shows only within the contours.
    Clip {
        contours: Vec<Contour>,
        even_odd: bool,
        rect: Option<[f32; 4]>,
        items: Vec<Item>,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Contour {
    pub points: Vec<Point>,
    pub closed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Paint {
    pub ink: Ink,
    pub alpha: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ink {
    /// `0xRRGGBBAA`.
    Color(u32),
    /// One of the app's, as a style has it.
    Theme(Token, f32),
    Gradient(Arc<Gradient>),
}

/// In the order `canvas.js` has them in.
const THEME: [Token; 12] = [
    Token::Ink,
    Token::Muted,
    Token::Faint,
    Token::Accent,
    Token::Good,
    Token::Caution,
    Token::Bad,
    Token::Card,
    Token::Popup,
    Token::Line,
    Token::Hover,
    Token::OnAccent,
];

#[derive(Clone, Debug, PartialEq)]
pub struct Gradient {
    /// From a circle to another: `x0 y0 r0 x1 y1 r1`. Otherwise from a point to
    /// another: `x0 y0 x1 y1`.
    pub radial: bool,
    pub at: [f32; 6],
    /// Sorted; the ink is no gradient.
    pub stops: Vec<(f32, Ink)>,
    /// What it was drawn under.
    pub matrix: Matrix,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub width: f32,
    pub cap: Cap,
    pub join: Join,
    pub miter: f32,
    pub dash: Vec<f32>,
    pub offset: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Text {
    pub text: String,
    pub style: Style,
    /// Of the top left corner, before `matrix`. The line is as high as
    /// [`Metrics::height`] says.
    pub at: Point,
    pub size: [f32; 2],
    pub matrix: Matrix,
    pub paint: Paint,
    /// Only the outline, this wide.
    pub outline: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub size: f32,
    pub bold: bool,
    pub letters: Letters,
}

/// What a text is written with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Letters {
    App,
    Mono,
    /// One of the plugin's: see [`fonts::get`].
    Own(usize),
}

impl Letters {
    /// As the script says it: 0, 1 or the font's place from 2 on.
    pub fn of(number: f64) -> Self {
        match number as usize {
            0 => Self::App,
            1 => Self::Mono,
            own => Self::Own(own - 2),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Drawn {
    pub image: Arc<Image>,
    /// In the image's pixels: `x y width height`.
    pub from: [f32; 4],
    pub to: [f32; 4],
    pub matrix: Matrix,
    pub alpha: f32,
    /// Made larger, its pixels flow into each other; else they stay squares.
    pub smooth: bool,
}

#[derive(Debug)]
pub struct Image {
    /// Never used twice while the program runs.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub source: Source,
}

#[derive(Debug)]
pub enum Source {
    /// Its place in the package.
    Asset(String),
    /// The script makes its pixels, again and again.
    Live(Arc<Live>),
}

/// Takes the pixels of the next picture, from any thread.
pub type Screen = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// Pixels on their way from a script to the screen, past the page: it isn't made
/// again for them.
#[derive(Default)]
pub struct Live {
    out: Mutex<Out>,
    /// Used again for the next picture: one may be megabytes.
    pub spare: Arc<Mutex<Vec<Vec<u8>>>>,
}

#[derive(Default)]
struct Out {
    screen: Option<Screen>,
    /// What was made before there was a screen.
    first: Option<Vec<u8>>,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Live")
    }
}

impl Live {
    /// Red, green, blue and alpha of each pixel. The screen gets blue first.
    pub fn write(&self, rgba: &[u8]) {
        let mut sheet = lock(&self.spare).pop().unwrap_or_default();
        sheet.resize(rgba.len(), 0);
        for (to, from) in sheet.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0) {
            *to = [from[2], from[1], from[0], from[3]];
        }
        let screen = {
            let mut out = lock(&self.out);
            match &out.screen {
                Some(screen) => screen.clone(),
                None => return out.first = Some(sheet),
            }
        };
        // It may hand back the picture before at once.
        screen(sheet);
    }

    pub fn show_on(&self, screen: Screen) {
        let first = {
            let mut out = lock(&self.out);
            out.screen = Some(screen.clone());
            out.first.take()
        };
        first.into_iter().for_each(|sheet| screen(sheet));
    }
}

impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

/// The widths of the app's font, for `measureText` and for where a text goes.
pub struct Metrics(Option<Face<'static>>);

impl Metrics {
    /// Without a font, widths are guessed.
    pub fn new(font: &'static [u8]) -> Self {
        Self(Face::parse(font, 0).ok())
    }

    fn face(&self, letters: Letters) -> Option<&Face<'static>> {
        match letters {
            Letters::Own(at) => fonts::get(at).map(|font| &font.face).or(self.0.as_ref()),
            _ => self.0.as_ref(),
        }
    }

    /// Of the line above and below the writing line.
    fn line(&self, Style { size, letters, .. }: Style) -> (f32, f32) {
        let Some(face) = self.face(letters) else { return (size * 0.9, size * 0.25) };
        let unit = size / f32::from(face.units_per_em());
        (f32::from(face.ascender()) * unit, -f32::from(face.descender()) * unit)
    }

    pub fn height(&self, style: Style) -> f32 {
        let (above, below) = self.line(style);
        above + below
    }

    fn width(&self, text: &str, style: Style) -> f32 {
        let wide = |c: char| if c.is_ascii() { 0.5 } else { 1.0 };
        let face = self.face(style.letters);
        let share = |c: char| match face {
            // The system's font with one width: about this.
            _ if style.letters == Letters::Mono => wide(c) * 1.2,
            Some(face) => {
                let advance = face.glyph_index(c).and_then(|glyph| face.glyph_hor_advance(glyph));
                advance.map_or(wide(c), |advance| f32::from(advance) / f32::from(face.units_per_em()))
            }
            None => wide(c),
        };
        text.chars().take(100_000).map(share).sum::<f32>() * style.size
    }

    /// The width, the font's ascent and descent, and those of these letters.
    pub fn measure(&self, text: &str, style: Style) -> [f32; 5] {
        let (above, below) = self.line(style);
        let boxes = self.face(style.letters).into_iter().flat_map(|face| {
            let unit = style.size / f32::from(face.units_per_em());
            text.chars().take(1_000).filter_map(move |c| {
                let bounds = face.glyph_bounding_box(face.glyph_index(c)?)?;
                Some((f32::from(bounds.y_max) * unit, -f32::from(bounds.y_min) * unit))
            })
        });
        let (high, low) = boxes.fold((0_f32, 0_f32), |(high, low), (a, b)| (high.max(a), low.max(b)));
        [self.width(text, style), above, below, high, low]
    }
}

/// What the page's canvases use again: images, and paths by canvas.
#[derive(Default)]
pub struct Shelf {
    images: HashMap<u32, Arc<Image>>,
    paths: HashMap<(String, u32), Arc<[u32]>>,
    path_words: usize,
}

impl Shelf {
    pub fn image(&mut self, id: u32, width: u32, height: u32, source: Source) -> Result<(), String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let area = |width: u32, height: u32| (width as usize).saturating_mul(height as usize);
        let used: usize = self.images.values().map(|image| area(image.width, image.height)).sum();
        let full = self.images.len() >= MAX_IMAGES || used.saturating_add(area(width, height)) > MAX_PIXELS;
        if width.max(height) > IMAGE_SIDE || area(width, height) > IMAGE_PIXELS as usize {
            let name = if let Source::Asset(asset) = &source { asset } else { "a bitmap" };
            return Err(format!("{name}: an image has at most {IMAGE_SIDE} pixels a side and 8 million in all"));
        }
        if width == 0 || height == 0 || full {
            return Err("too many or too large images: close() what isn't shown any more".into());
        }
        let image = Image { id: NEXT.fetch_add(1, Ordering::Relaxed), width, height, source };
        self.images.insert(id, Arc::new(image));
        Ok(())
    }

    /// Where the pixels of this size of a bitmap go that the script fills.
    pub fn live(&self, id: u32, bytes: usize) -> Result<Arc<Live>, String> {
        let image = self.images.get(&id).ok_or("this bitmap was closed")?;
        let Source::Live(live) = &image.source else {
            return Err("only what createBitmap() made can be written".into());
        };
        let wanted = image.width as usize * image.height as usize * 4;
        if bytes != wanted {
            return Err(format!("{} by {} pixels are {wanted} bytes, not {bytes}", image.width, image.height));
        }
        Ok(live.clone())
    }

    pub fn close(&mut self, id: u32) {
        self.images.remove(&id);
    }

    /// The commands of a `Path2D`. `first`: all others of this canvas are gone.
    pub fn path(&mut self, canvas: &str, id: u32, bytes: &[u8], first: bool) -> Result<(), String> {
        if first {
            self.paths.retain(|(own, _), _| own != canvas);
        }
        let words = words(bytes)?;
        self.paths.insert((canvas.into(), id), words.into());
        self.path_words = self.paths.values().map(|path| path.len()).sum();
        if self.paths.len() > MAX_PATHS || self.path_words > MAX_PATH_WORDS {
            self.paths.clear();
            return Err("too many paths".into());
        }
        Ok(())
    }
}

/// Width and height of a PNG, JPEG or WebP as it is drawn: turned as it says.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    use rune_image::{ImageLimits, RasterFormat, probe_raster_with_format};
    let (about, format) = probe_raster_with_format(bytes, ImageLimits::new()).ok()?;
    let fits = matches!(format, RasterFormat::Png | RasterFormat::Jpeg | RasterFormat::Webp);
    fits.then(|| about.upright_size.unwrap_or(about.encoded_size).into())
}

fn words(bytes: &[u8]) -> Result<Vec<u32>, String> {
    let (words, rest) = bytes.as_chunks();
    if !rest.is_empty() {
        return Err("the commands end in the middle of one".into());
    }
    Ok(words.iter().map(|word| u32::from_le_bytes(*word)).collect())
}

/// Reads the commands of `canvas`. Numbers that are none make a command do
/// nothing, as in browsers; what `canvas.js` never writes is an error.
pub fn read(canvas: &str, bytes: &[u8], texts: &str, shelf: &Shelf, metrics: &Metrics) -> Result<Picture, String> {
    let texts: Vec<String> = match serde_json::from_str(texts) {
        Ok(Json::Array(texts)) => texts.iter().map(|text| text.as_str().unwrap_or_default().into()).collect(),
        _ => return Err("the texts are no list".into()),
    };
    let mut pen = Pen::new(canvas, &texts, shelf, metrics);
    commands(&words(bytes)?, |code, args| pen.command(code, args))?;
    pen.finish()
}

fn commands(words: &[u32], mut run: impl FnMut(u32, &[u32]) -> Result<(), String>) -> Result<(), String> {
    let mut at = 0;
    while let Some(head) = words.get(at) {
        let (code, count) = (head & 0xFF, (head >> 8) as usize);
        let args = words.get(at + 1..at + 1 + count).ok_or("the commands end in the middle of one")?;
        run(code, args)?;
        at += 1 + count;
    }
    Ok(())
}

/// What a path is, where the app can draw that faster than its outline.
#[derive(Clone, Copy, Default, PartialEq)]
enum Plain {
    #[default]
    Nothing,
    Round([f32; 4], f32),
    Other,
}

#[derive(Clone, Default)]
struct Outline {
    contours: Vec<Contour>,
    plain: Plain,
    /// The last point and the contour's first, before the transform.
    last: Option<Point>,
    first: Point,
}

struct Pen<'a> {
    canvas: &'a str,
    texts: &'a [String],
    shelf: &'a Shelf,
    metrics: &'a Metrics,
    matrix: Matrix,
    alpha: f32,
    fill: Ink,
    stroke: Ink,
    gradients: HashMap<u32, Arc<Gradient>>,
    line: Line,
    /// The same with the transform's scale, until either changes.
    scaled: Option<Arc<Line>>,
    style: Style,
    align: u32,
    baseline: u32,
    path: Outline,
    items: Vec<Item>,
    /// Open clips, with what was drawn before each.
    clips: Vec<(Item, Vec<Item>)>,
    used: Used,
}

#[derive(Default)]
struct Used {
    items: usize,
    points: usize,
    layers: usize,
    clips: usize,
    /// The last item was a shape.
    shape: bool,
}

fn apply(m: &Matrix, [x, y]: Point) -> Point {
    let keep = |value: f32| if value.is_nan() { 0.0 } else { value.clamp(-FAR, FAR) };
    [keep(m[0] * x + m[2] * y + m[4]), keep(m[1] * x + m[3] * y + m[5])]
}

impl<'a> Pen<'a> {
    fn new(canvas: &'a str, texts: &'a [String], shelf: &'a Shelf, metrics: &'a Metrics) -> Self {
        let line = Line { width: 1.0, cap: Cap::Butt, join: Join::Miter, miter: 10.0, dash: Vec::new(), offset: 0.0 };
        Self {
            canvas,
            texts,
            shelf,
            metrics,
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            alpha: 1.0,
            fill: Ink::Color(0xFF),
            stroke: Ink::Color(0xFF),
            gradients: HashMap::new(),
            line,
            scaled: None,
            style: Style { size: 10.0, bold: false, letters: Letters::App },
            align: 0,
            baseline: 0,
            path: Outline::default(),
            items: Vec::new(),
            clips: Vec::new(),
            used: Used::default(),
        }
    }

    fn finish(mut self) -> Result<Picture, String> {
        let open = self.clips.len();
        self.unclip(open)?;
        Ok(Picture { items: self.items, size: self.used.items + self.used.points })
    }

    #[allow(clippy::too_many_lines)]
    fn command(&mut self, code: u32, args: &[u32]) -> Result<(), String> {
        let wrong = || format!("bad command {code}");
        /// Its numbers as floats, and whether all of them are finite.
        fn floats<const N: usize>(args: &[u32]) -> Option<([f32; N], bool)> {
            let args: [u32; N] = args.try_into().ok()?;
            let numbers = args.map(f32::from_bits);
            Some((numbers, numbers.iter().all(|number| number.is_finite())))
        }
        // Path commands are in `Path2D`s too.
        if (20..40).contains(&code) {
            return self.outline(code, args, true);
        }
        match code {
            1 => {
                let (matrix, finite) = floats::<6>(args).ok_or_else(wrong)?;
                if finite {
                    self.matrix = matrix;
                    self.scaled = None;
                }
            }
            2 => {
                let ([alpha], _) = floats(args).ok_or_else(wrong)?;
                self.alpha = if alpha.is_nan() { 1.0 } else { alpha.clamp(0.0, 1.0) };
            }
            3 | 4 => {
                let &[kind, value] = args else { return Err(wrong()) };
                let ink = match kind {
                    2 => Ink::Gradient(self.gradients.get(&value).ok_or("there is no such gradient")?.clone()),
                    _ => plain_ink(kind, value)?,
                };
                *(if code == 3 { &mut self.fill } else { &mut self.stroke }) = ink;
            }
            5 => {
                let ([width, cap, join, miter], finite) = floats(args).ok_or_else(wrong)?;
                if finite {
                    let caps = [Cap::Butt, Cap::Round, Cap::Square];
                    let joins = [Join::Miter, Join::Round, Join::Bevel];
                    self.line.width = width.clamp(0.0, 10_000.0);
                    self.line.cap = *caps.get(cap as usize).ok_or_else(wrong)?;
                    self.line.join = *joins.get(join as usize).ok_or_else(wrong)?;
                    self.line.miter = miter.clamp(0.0, 100.0);
                    self.scaled = None;
                }
            }
            6 => {
                let numbers: Vec<f32> = args.iter().map(|word| f32::from_bits(*word)).collect();
                let (offset, dash) = numbers.split_first().ok_or_else(wrong)?;
                let fits = dash.len() <= 64 && numbers.iter().all(|number| number.is_finite());
                // Dots closer than can be seen are a line.
                let seen = dash.iter().all(|part| *part >= 0.0) && dash.iter().sum::<f32>() > 0.1;
                self.line.dash = if fits && seen { dash.to_vec() } else { Vec::new() };
                self.line.offset = if offset.is_finite() { *offset } else { 0.0 };
                self.scaled = None;
            }
            7 => {
                let ([size, bold, letters], finite) = floats(args).ok_or_else(wrong)?;
                if finite {
                    let letters = Letters::of(letters.into());
                    self.style = Style { size: size.clamp(0.0, 1_000.0), bold: bold != 0.0, letters };
                }
            }
            8 => {
                let ([align, baseline], _) = floats(args).ok_or_else(wrong)?;
                (self.align, self.baseline) = (align as u32, baseline as u32);
            }
            9 => self.gradient(args)?,
            40..=42 => {
                let &[handle, rule] = args else { return Err(wrong()) };
                let path = if handle == 0 {
                    // Each time it is drawn it is there once more.
                    self.spend(self.path.contours.iter().map(|contour| contour.points.len()).sum())?;
                    None
                } else {
                    Some(self.stored(handle)?)
                };
                match code {
                    40 => {
                        let path = path.unwrap_or_else(|| self.path.clone());
                        self.fill_outline(path, rule == 1)?;
                    }
                    41 => {
                        let contours = path.map_or_else(|| self.path.contours.clone(), |path| path.contours);
                        self.stroke_contours(contours)?;
                    }
                    _ => {
                        let path = path.unwrap_or_else(|| self.path.clone());
                        self.clip(path, rule == 1)?;
                    }
                }
            }
            43 => {
                let &[count] = args else { return Err(wrong()) };
                self.unclip(count as usize)?;
            }
            44 | 45 => {
                let (rect, finite) = floats::<4>(args).ok_or_else(wrong)?;
                if finite {
                    let before = take(&mut self.path);
                    self.rect(rect);
                    let path = std::mem::replace(&mut self.path, before);
                    if code == 44 {
                        self.fill_outline(path, false)?;
                    } else {
                        self.stroke_contours(path.contours)?;
                    }
                }
            }
            46 => self.text(args)?,
            47 => self.image(args)?,
            _ => return Err(wrong()),
        }
        Ok(())
    }

    fn gradient(&mut self, args: &[u32]) -> Result<(), String> {
        let (head, stops) = args.split_at_checked(8).ok_or("bad gradient")?;
        let (stops, rest) = stops.as_chunks::<3>();
        if !rest.is_empty() || stops.len() > MAX_STOPS || self.gradients.len() > 10_000 {
            return Err("bad gradient".into());
        }
        let mut at = [0.0; 6];
        for (to, from) in at.iter_mut().zip(&head[2..]) {
            *to = f32::from_bits(*from);
        }
        let mut read = Vec::with_capacity(stops.len());
        for [offset, kind, value] in stops {
            read.push((f32::from_bits(*offset), plain_ink(*kind, *value)?));
        }
        if at.iter().chain(read.iter().map(|(offset, _)| offset)).any(|number| !number.is_finite()) {
            return Err("bad gradient".into());
        }
        read.sort_by(|a, b| a.0.total_cmp(&b.0));
        let gradient = Gradient { radial: head[1] == 1, at, stops: read, matrix: self.matrix };
        self.gradients.insert(head[0], Arc::new(gradient));
        Ok(())
    }

    fn stored(&mut self, handle: u32) -> Result<Outline, String> {
        let path = self.shelf.paths.get(&(self.canvas.to_string(), handle)).ok_or("there is no such path")?.clone();
        // Reading it takes its time, whatever comes of it.
        self.spend(path.len() / 64)?;
        let before = take(&mut self.path);
        let drawn = commands(&path, |code, args| self.outline(code, args, false));
        let path = std::mem::replace(&mut self.path, before);
        drawn.map(|()| path)
    }

    /// A path command. `nests`: a path may come in here, so that none can
    /// contain itself.
    fn outline(&mut self, code: u32, args: &[u32], nests: bool) -> Result<(), String> {
        let numbers: Vec<f32> = args.iter().map(|word| f32::from_bits(*word)).collect();
        if numbers.iter().any(|number| !number.is_finite()) {
            return Ok(());
        }
        match (code, &numbers[..]) {
            (20, []) => self.path = Outline::default(),
            (21, &[x, y]) => {
                self.begin([x, y]);
                // A path that is used again has all of its contours again.
                self.spend(1)?;
            }
            (22, &[x, y]) => self.line_to([x, y])?,
            (23, &[x1, y1, x, y]) => {
                let from = self.start([x1, y1]);
                // The same curve with two points.
                let near = |a: f32, b: f32| a + (b - a) * 2.0 / 3.0;
                let (one, two) = ([near(from[0], x1), near(from[1], y1)], [near(x, x1), near(y, y1)]);
                self.curve(from, one, two, [x, y])?;
            }
            (24, &[x1, y1, x2, y2, x, y]) => {
                let from = self.start([x1, y1]);
                self.curve(from, [x1, y1], [x2, y2], [x, y])?;
            }
            (25, &[x, y, rx, ry, turn, start, end, back]) => {
                self.arc([x, y], [rx, ry], turn, start, end, back != 0.0)?;
            }
            (26, &[x1, y1, x2, y2, radius]) => self.arc_to([x1, y1], [x2, y2], radius)?,
            (27, &[x, y, width, height]) => {
                self.rect([x, y, width, height]);
                self.spend(5)?;
            }
            (28, &[x, y, width, height, a, b, c, d]) => self.round_rect([x, y, width, height], [a, b, c, d])?,
            (29, []) => {
                let first = self.path.first;
                if let Some(contour) = self.path.contours.last_mut().filter(|contour| !contour.points.is_empty()) {
                    contour.closed = true;
                    self.path.last = Some(first);
                }
            }
            (30, &[handle]) if nests => {
                let path = self.stored(handle as u32)?;
                self.path.plain = Plain::Other;
                self.path.contours.extend(path.contours);
            }
            _ => return Err(format!("bad command {code}")),
        }
        Ok(())
    }

    fn spend(&mut self, points: usize) -> Result<(), String> {
        self.used.points += points;
        if self.used.points > MAX_POINTS { Err("too many points".into()) } else { Ok(()) }
    }

    fn begin(&mut self, at: Point) {
        self.path.plain = Plain::Other;
        // Two in a row are one.
        if self.path.contours.last().is_some_and(|contour| contour.points.len() == 1 && !contour.closed) {
            self.path.contours.pop();
        }
        self.path.contours.push(Contour { points: vec![apply(&self.matrix, at)], closed: false });
        (self.path.last, self.path.first) = (Some(at), at);
    }

    /// Where a line goes on from; `at` when there is nothing yet.
    fn start(&mut self, at: Point) -> Point {
        match self.path.last {
            None => {
                self.begin(at);
                at
            }
            Some(last) => {
                self.path.plain = Plain::Other;
                // After a closed contour a new one starts at its first point.
                if self.path.contours.last().is_none_or(|contour| contour.closed) {
                    self.begin(last);
                }
                last
            }
        }
    }

    fn push(&mut self, point: Point) {
        if let Some(contour) = self.path.contours.last_mut()
            && contour.points.last() != Some(&point)
        {
            contour.points.push(point);
        }
    }

    fn line_to(&mut self, to: Point) -> Result<(), String> {
        self.spend(1)?;
        self.start(to);
        self.push(apply(&self.matrix, to));
        self.path.last = Some(to);
        Ok(())
    }

    fn curve(&mut self, from: Point, one: Point, two: Point, to: Point) -> Result<(), String> {
        let [p0, p1, p2, p3] = [from, one, two, to].map(|point| apply(&self.matrix, point));
        // How far it bends, by the second differences of its points.
        let bend = |a: Point, b: Point, c: Point| (a[0] - 2.0 * b[0] + c[0]).hypot(a[1] - 2.0 * b[1] + c[1]);
        let pieces = (bend(p0, p1, p2).max(bend(p1, p2, p3)) * 0.75 / NEAR).sqrt().ceil().clamp(1.0, 64.0);
        self.spend(pieces as usize)?;
        for i in 1..=pieces as usize {
            let t = i as f32 / pieces;
            let s = 1.0 - t;
            let parts = [s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t];
            let sum =
                |axis: usize| parts[0] * p0[axis] + parts[1] * p1[axis] + parts[2] * p2[axis] + parts[3] * p3[axis];
            self.push([sum(0), sum(1)]);
        }
        self.path.last = Some(to);
        Ok(())
    }

    fn arc(&mut self, at: Point, radii: Point, turn: f32, start: f32, end: f32, back: bool) -> Result<(), String> {
        let radii = radii.map(f32::abs);
        // Once around at most, in the direction asked for.
        let whole = if back { start - end >= TAU - 1e-4 } else { end - start >= TAU - 1e-4 };
        let sweep = match (whole, back) {
            (true, false) => TAU,
            (true, true) => -TAU,
            (false, false) => (end - start).rem_euclid(TAU),
            (false, true) => -(start - end).rem_euclid(TAU),
        };
        let (sin, cos) = turn.sin_cos();
        let point = |angle: f32| {
            let (y, x) = angle.sin_cos();
            let (x, y) = (x * radii[0], y * radii[1]);
            [at[0] + x * cos - y * sin, at[1] + x * sin + y * cos]
        };
        let alone = self.path.contours.is_empty();
        let m = self.matrix;
        let scale = m[0].hypot(m[1]).max(m[2].hypot(m[3]));
        let radius = (radii[0].max(radii[1]) * scale).clamp(0.0, FAR);
        let step = if radius <= NEAR { PI } else { 2.0 * (1.0 - NEAR / radius).acos() };
        let pieces = (sweep.abs() / step).ceil().clamp(1.0, 256.0);
        self.spend(pieces as usize + 1)?;
        let first = point(start);
        if self.path.last.is_some() {
            self.line_to(first)?;
        } else {
            self.begin(first);
        }
        for i in 1..=pieces as usize {
            self.push(apply(&m, point(start + sweep * (i as f32 / pieces))));
        }
        self.path.last = Some(point(start + sweep));
        // Turned and scaled the same in all directions, a circle stays one.
        let even = (m[0] - m[3]).abs() + (m[1] + m[2]).abs() < 1e-3 * scale
            || (m[0] + m[3]).abs() + (m[1] - m[2]).abs() < 1e-3 * scale;
        if alone && whole && even && radii[0] == radii[1] {
            let [x, y] = apply(&m, at);
            self.path.plain = Plain::Round([x - radius, y - radius, 2.0 * radius, 2.0 * radius], radius);
        }
        Ok(())
    }

    fn arc_to(&mut self, corner: Point, to: Point, radius: f32) -> Result<(), String> {
        let from = self.start(corner);
        let away = |p: Point| [p[0] - corner[0], p[1] - corner[1]];
        let (a, b) = (away(from), away(to));
        let (long_a, long_b) = (a[0].hypot(a[1]), b[0].hypot(b[1]));
        let cross = a[0] * b[1] - a[1] * b[0];
        if radius <= 0.0 || long_a * long_b <= f32::EPSILON || cross.abs() <= 1e-6 * long_a * long_b {
            return self.line_to(corner);
        }
        let half = (cross.abs()).atan2(a[0] * b[0] + a[1] * b[1]) / 2.0;
        let far = radius / half.tan();
        let touch = |side: Point, long: f32| [corner[0] + side[0] / long * far, corner[1] + side[1] / long * far];
        let (one, two) = (touch(a, long_a), touch(b, long_b));
        let middle = [a[0] / long_a + b[0] / long_b, a[1] / long_a + b[1] / long_b];
        let reach = radius / half.sin() / middle[0].hypot(middle[1]);
        let centre = [corner[0] + middle[0] * reach, corner[1] + middle[1] * reach];
        let angle = |p: Point| (p[1] - centre[1]).atan2(p[0] - centre[0]);
        self.line_to(one)?;
        self.arc(centre, [radius; 2], 0.0, angle(one), angle(two), cross > 0.0)?;
        self.path.plain = Plain::Other;
        Ok(())
    }

    fn rect(&mut self, [x, y, width, height]: [f32; 4]) {
        let alone = self.path.contours.is_empty();
        let corners = [[x, y], [x + width, y], [x + width, y + height], [x, y + height]];
        let points: Vec<Point> = corners.iter().map(|corner| apply(&self.matrix, *corner)).collect();
        let straight = self.matrix[1] == 0.0 && self.matrix[2] == 0.0;
        self.path.plain = if alone && straight { Plain::Round(bounds(&points), 0.0) } else { Plain::Other };
        self.path.contours.push(Contour { points, closed: true });
        (self.path.last, self.path.first) = (Some([x, y]), [x, y]);
    }

    fn round_rect(&mut self, [x, y, width, height]: [f32; 4], radii: [f32; 4]) -> Result<(), String> {
        let (x, y, width, height) = (x + width.min(0.0), y + height.min(0.0), width.abs(), height.abs());
        let radii = radii.map(|radius| radius.max(0.0));
        let [a, b, c, d] = radii;
        // Corners that would meet become smaller together.
        let fits = [(width, a + b), (height, b + c), (width, c + d), (height, d + a)];
        let share = fits.iter().filter(|(_, sum)| *sum > 0.0).fold(1_f32, |share, (side, sum)| share.min(side / sum));
        let [a, b, c, d] = radii.map(|radius| radius * share);
        let alone = self.path.contours.is_empty();
        self.begin([x + a, y]);
        let quarter = PI / 2.0;
        let corners = [
            ([x + width - b, y + b], b, -quarter),
            ([x + width - c, y + height - c], c, 0.0),
            ([x + d, y + height - d], d, quarter),
            ([x + a, y + a], a, PI),
        ];
        for (centre, radius, start) in corners {
            self.arc(centre, [radius; 2], 0.0, start, start + quarter, false)?;
        }
        if let Some(contour) = self.path.contours.last_mut() {
            contour.closed = true;
        }
        let m = self.matrix;
        self.path.plain = Plain::Other;
        if alone && m[1] == 0.0 && m[2] == 0.0 && (m[0].abs() - m[3].abs()).abs() < 1e-3 && a == b && b == c && c == d {
            let corners = [apply(&m, [x, y]), apply(&m, [x + width, y + height])];
            self.path.plain = Plain::Round(bounds(&corners), a * m[0].abs());
        }
        (self.path.last, self.path.first) = (Some([x, y]), [x, y]);
        Ok(())
    }

    fn paint(&self, ink: &Ink) -> Paint {
        Paint { ink: ink.clone(), alpha: self.alpha }
    }

    fn add(&mut self, item: Item) -> Result<(), String> {
        let shape = matches!(item, Item::Fill { .. } | Item::Rect { .. } | Item::Stroke { .. });
        self.used.items += 1;
        self.used.layers += usize::from(!shape || !self.used.shape);
        self.used.shape = shape;
        if self.used.items > MAX_ITEMS || self.used.layers > MAX_LAYERS {
            return Err("too much on the canvas at once".into());
        }
        self.items.push(item);
        Ok(())
    }

    fn fill_outline(&mut self, path: Outline, even_odd: bool) -> Result<(), String> {
        let paint = self.paint(&self.fill);
        if let Plain::Round(rect, radius) = path.plain {
            return self.add(Item::Rect { rect, radius, paint });
        }
        let contours: Vec<_> = path.contours.into_iter().filter(|contour| contour.points.len() > 2).collect();
        if contours.is_empty() { Ok(()) } else { self.add(Item::Fill { contours, even_odd, paint }) }
    }

    fn scale(&self) -> f32 {
        let m = self.matrix;
        (m[0] * m[3] - m[1] * m[2]).abs().sqrt().min(FAR)
    }

    fn stroke_contours(&mut self, contours: Vec<Contour>) -> Result<(), String> {
        let contours: Vec<_> = contours.into_iter().filter(|contour| contour.points.len() > 1).collect();
        if contours.is_empty() {
            return Ok(());
        }
        let scale = self.scale();
        let line = self.scaled.get_or_insert_with(|| {
            let dash = self.line.dash.iter().map(|part| part * scale).collect();
            let (width, offset) = (self.line.width * scale, self.line.offset * scale);
            Arc::new(Line { width, offset, dash, ..self.line.clone() })
        });
        let line = line.clone();
        if line.width <= 0.0 {
            return Ok(());
        }
        // Every dash is a shape of its own.
        let period: f32 = line.dash.iter().sum();
        if period > 0.0 {
            let long = |contour: &Contour| -> f32 {
                contour.points.windows(2).map(|pair| (pair[1][0] - pair[0][0]).hypot(pair[1][1] - pair[0][1])).sum()
            };
            let length: f32 = contours.iter().map(long).sum();
            self.spend((length / period).min(1e9) as usize * line.dash.len())?;
        }
        let paint = self.paint(&self.stroke);
        self.add(Item::Stroke { contours, line, paint })
    }

    fn clip(&mut self, path: Outline, even_odd: bool) -> Result<(), String> {
        self.used.clips += 1;
        if self.used.clips > MAX_CLIPS {
            return Err("too many clips".into());
        }
        let rect = match path.plain {
            Plain::Round(rect, 0.0) => Some(rect),
            // Nothing shows through an empty path.
            Plain::Nothing => Some([0.0; 4]),
            _ => None,
        };
        let clip = Item::Clip { contours: path.contours, even_odd, rect, items: Vec::new() };
        self.clips.push((clip, take(&mut self.items)));
        self.used.shape = false;
        Ok(())
    }

    fn unclip(&mut self, count: usize) -> Result<(), String> {
        for _ in 0..count {
            let (mut clip, before) = self.clips.pop().ok_or("more clips end than began")?;
            let inside = std::mem::replace(&mut self.items, before);
            if let Item::Clip { items, .. } = &mut clip {
                *items = inside;
            }
            self.add(clip)?;
        }
        Ok(())
    }

    fn text(&mut self, args: &[u32]) -> Result<(), String> {
        let &[id, x, y, most, outline] = args else { return Err("bad text".into()) };
        let text = self.texts.get(id as usize).ok_or("there is no such text")?;
        let [x, y, most] = [x, y, most].map(f32::from_bits);
        if text.is_empty() || !x.is_finite() || !y.is_finite() || self.style.size < 0.5 || most == 0.0 {
            return Ok(());
        }
        let text: String = text.chars().take(MAX_TEXT).collect();
        let mut style = self.style;
        let mut width = self.metrics.width(&text, style);
        if most > 0.0 && width > most {
            style.size *= most / width;
            width = most;
        }
        let (above, below) = self.metrics.line(style);
        let left = match self.align {
            1 => x - width / 2.0,
            2 | 4 => x - width,
            _ => x,
        };
        let top = match self.baseline {
            0 => y - above,
            1 | 4 => y - (above - style.size * 0.88),
            2 => y - above + style.size * 0.38,
            _ => y - above - below + (below - style.size * 0.12),
        };
        let outline = (outline == 1).then_some(self.line.width);
        let paint = self.paint(if outline.is_some() { &self.stroke } else { &self.fill });
        let size = [width, above + below];
        self.add(Item::Text(Box::new(Text { text, style, at: [left, top], size, matrix: self.matrix, paint, outline })))
    }

    fn image(&mut self, args: &[u32]) -> Result<(), String> {
        let (id, numbers) = args.split_first().ok_or("bad image")?;
        let (smooth, numbers) = numbers.split_last().ok_or("bad image")?;
        let numbers: Vec<f32> = numbers.iter().map(|word| f32::from_bits(*word)).collect();
        let image = self.shelf.images.get(id).ok_or("there is no such image")?.clone();
        let &[sx, sy, sw, sh, x, y, w, h] = &numbers[..] else { return Err("bad image".into()) };
        let sized = [sw, sh, w, h].iter().all(|side| *side > 0.0 && *side < FAR);
        if !sized || numbers.iter().any(|number| !number.is_finite()) {
            return Ok(());
        }
        let (from, to) = ([sx, sy, sw, sh], [x, y, w, h]);
        self.add(Item::Image(Box::new(Drawn {
            image,
            from,
            to,
            matrix: self.matrix,
            alpha: self.alpha,
            smooth: *smooth != 0,
        })))
    }
}

fn plain_ink(kind: u32, value: u32) -> Result<Ink, String> {
    match kind {
        0 => Ok(Ink::Color(value)),
        1 => {
            let token = THEME.get((value & 0xFF) as usize).ok_or("there is no such colour")?;
            Ok(Ink::Theme(*token, (value >> 8).min(255) as f32 / 255.0))
        }
        _ => Err("there is no such colour".into()),
    }
}

fn bounds(points: &[Point]) -> [f32; 4] {
    let (mut low, mut high) = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
    for point in points {
        for axis in 0..2 {
            low[axis] = low[axis].min(point[axis]);
            high[axis] = high[axis].max(point[axis]);
        }
    }
    [low[0], low[1], high[0] - low[0], high[1] - low[1]]
}
