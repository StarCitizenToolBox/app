//! Pictures from the user's files on a plugin's page, `<image source>`: read
//! and decoded away from the window, no larger than they are shown, and only
//! while they are in sight. All pages share the memory for them.

use super::draw::heights;
use super::window::Open;
use crate::state::{Handle, Main};
use rune::{
    Image, ImageCache, ImageLimits, ImageSlot, IntersectionSpec, Pixels, RasterFormat, SurfaceFit, Tx,
    probe_raster_with_format,
};
use sctoolbox_plugins::module::HostError;
use sctoolbox_plugins::pictures::unreadable;
use sctoolbox_plugins::tree::Node;
use sctoolbox_plugins::{ErrorKind, Session};
use serde_json::{Value as Json, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Of a file.
const MOST_BYTES: u64 = 100 << 20;
/// Of a picture, as its header says before anything is decoded: 8K and more.
const MOST_PIXELS: u64 = 50_000_000;
const LONGEST_SIDE: u32 = 16_384;
/// Of what was decoded. Those in sight stay, whatever they take.
const KEPT: usize = 256 << 20;
/// So far above and below what is in sight they are made ready, in points: a
/// fast wheel takes a fifth of a second for it.
const AHEAD: f32 = 600.0;
const LARGEST_SHOWN: u32 = 8192;
/// Of an animation: with more bytes its pictures are decoded as they come, and
/// only two are kept.
const KEPT_MOVING: u64 = 8 << 20;
/// Of an animation of the plugin's or from the net.
const MOVING_SIDE: u32 = 2048;

/// Which file: with the time it was changed, another one is another picture.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    scope: String,
    path: String,
    modified: u64,
}

impl Source {
    pub fn of(node: &Node) -> Option<Self> {
        let source = node.props.get("source")?;
        let text = |name: &str| source[name].as_str().map(str::to_string);
        let modified = source["modified"].as_f64().unwrap_or_default() as u64;
        Some(Self { scope: text("scope")?, path: text("path")?, modified })
    }

    fn args(&self) -> Json {
        json!({ "scope": self.scope, "path": self.path })
    }
}

/// How large one is needed, in pixels. In steps, so that a window that changes
/// its size doesn't ask for another with every pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Want {
    width: u32,
    height: u32,
    cover: bool,
}

impl Want {
    fn new((width, height): (f32, f32), cover: bool) -> Self {
        let step = |side: f32| {
            let steps = (side.max(16.0).log2() * 4.0 - 0.01).ceil() / 4.0;
            (steps.exp2().round() as u32).min(LARGEST_SHOWN)
        };
        Self { width: step(width), height: step(height), cover }
    }
}

/// Read and decoded at the same time: half of the processor at most.
fn at_once() -> usize {
    std::thread::available_parallelism().map_or(2, |threads| (threads.get() / 2).clamp(2, 8))
}

/// Counted with what the program is still busy with.
pub struct Job(Arc<AtomicUsize>);

impl Job {
    pub fn new(jobs: &Arc<AtomicUsize>) -> Self {
        jobs.fetch_add(1, Relaxed);
        Self(jobs.clone())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

struct Made {
    want: Want,
    /// Letting go of it ends the work on it.
    image: Image,
    /// Until it is ready; the slot until somebody began with it.
    pending: Option<(Option<ImageSlot>, Job)>,
    shown: bool,
    used: u64,
}

#[derive(Default)]
struct Photo {
    /// As its header says.
    natural: Option<[u32; 2]>,
    problem: Option<String>,
    made: Vec<Made>,
}

/// What all pages have together.
#[derive(Default)]
struct Shelf {
    cache: Option<ImageCache>,
    pages: u64,
    asked: u64,
    clock: u64,
    photos: HashMap<(u64, Source), Photo>,
}

#[derive(Clone, Default)]
pub struct Shelves(Rc<RefCell<Shelf>>);

impl Shelves {
    /// For a page that opens.
    pub fn page(&self) -> Photos {
        let mut shelf = self.0.borrow_mut();
        shelf.pages += 1;
        Photos { shelf: self.0.clone(), page: shelf.pages, sights: HashMap::new() }
    }
}

/// Where one is on the page.
struct Sight {
    source: Source,
    cover: bool,
    /// In pixels.
    size: Option<(f32, f32)>,
    top: f32,
    seen: bool,
    /// The list it is in, by its key, its row, and how high that is.
    row: Option<(String, usize, f32)>,
    /// So far from what is in sight of its list, while that isn't too far.
    near: Option<f32>,
    told: bool,
    on_load: Option<u64>,
    on_error: Option<u64>,
}

/// Those of one page.
pub struct Photos {
    shelf: Rc<RefCell<Shelf>>,
    page: u64,
    sights: HashMap<u32, Sight>,
}

impl Drop for Photos {
    fn drop(&mut self) {
        self.shelf.borrow_mut().photos.retain(|(page, _), _| *page != self.page);
    }
}

/// What there is to draw.
pub struct Look {
    pub pixels: Option<Pixels>,
    pub natural: Option<[u32; 2]>,
    pub failed: bool,
    /// It is an animation.
    pub moves: bool,
}

/// To be read and decoded.
struct Begun {
    source: Source,
    slot: ImageSlot,
}

impl Photos {
    /// Takes over what the page shows now.
    pub fn follow(&mut self, page: &Node) {
        type Row = (String, usize, f32);
        fn visit(node: &Node, row: Option<&Row>, sights: &mut HashMap<u32, Sight>, there: &mut HashSet<u32>) {
            if node.kind == "image"
                && let Some(source) = Source::of(node)
            {
                there.insert(node.id);
                let cover = is_cover(node);
                let new = || Sight {
                    source: source.clone(),
                    cover,
                    size: None,
                    top: 0.0,
                    seen: false,
                    row: None,
                    near: None,
                    told: false,
                    on_load: None,
                    on_error: None,
                };
                let sight = sights.entry(node.id).or_insert_with(new);
                sight.told &= sight.source == source;
                (sight.source, sight.cover, sight.row) = (source, cover, row.cloned());
                (sight.on_load, sight.on_error) = (node.handler("onLoad"), node.handler("onError"));
            }
            if node.kind != "list" {
                return node.children.iter().for_each(|child| visit(child, row, sights, there));
            }
            let (heights, first) = (heights(node), node.count("first").unwrap_or(0));
            for (i, child) in node.children.iter().enumerate() {
                let height = heights.get(first + i).or(heights.last()).copied().unwrap_or(32.0);
                let row = (node.text("key").to_string(), first + i, height);
                visit(child, Some(&row), sights, there);
            }
        }
        let mut there = HashSet::new();
        visit(page, None, &mut self.sights, &mut there);
        self.sights.retain(|id, _| there.contains(id));
    }

    /// The rows of a list that are in sight. Those after and before them are made
    /// ready too: `on_intersection` doesn't look out of what scrolls.
    fn near(&mut self, lists: &HashMap<String, Range<usize>>) {
        for sight in self.sights.values_mut() {
            sight.near = sight.row.as_ref().and_then(|(list, row, height)| {
                let shown = lists.get(list)?;
                let rows = shown.start.saturating_sub(*row).max((row + 1).saturating_sub(shown.end));
                Some(rows as f32 * height).filter(|far| *far < AHEAD)
            });
        }
    }

    pub fn is_empty(&self) -> bool {
        self.sights.is_empty()
    }

    /// The one that fits, or another of the same file until that is there.
    pub fn look(&self, node: u32, source: &Source) -> Look {
        let shelf = self.shelf.borrow();
        let Some(photo) = shelf.photos.get(&(self.page, source.clone())) else {
            return Look { pixels: None, natural: None, failed: false, moves: false };
        };
        let want = self.sights.get(&node).and_then(|sight| Some(Want::new(sight.size?, sight.cover)));
        let ready = || photo.made.iter().filter(|made| made.pending.is_none());
        let best = ready()
            .find(|made| Some(made.want) == want)
            .or_else(|| ready().max_by_key(|made| u64::from(made.want.width) * u64::from(made.want.height)));
        let moves = best.is_some_and(|made| made.image.is_animated());
        let pixels = best.map(|made| made.image.pixels().clone());
        Look { failed: pixels.is_none() && photo.problem.is_some(), pixels, natural: photo.natural, moves }
    }

    /// An animation that is no file of the user's. Ready once the cache says so.
    pub fn animation(&self, cache: impl FnOnce() -> ImageCache, bytes: Vec<u8>) -> Image {
        let shelf = &mut *self.shelf.borrow_mut();
        shelf.asked += 1;
        let mut key = [1; 32];
        key[..8].copy_from_slice(&shelf.asked.to_le_bytes());
        let limits = ImageLimits::new().with_max_side(MOVING_SIDE).with_stream_animations_over(KEPT_MOVING);
        shelf.cache.get_or_insert_with(cache).load_keyed_with_limits(key, bytes, limits)
    }

    /// Asks for what came into sight, lets go of what left it, and says what to
    /// begin with.
    fn settle(&mut self, waker: impl FnOnce() -> ImageCache, jobs: &Arc<AtomicUsize>, session: &Session) -> Vec<Begun> {
        let shelf = &mut *self.shelf.borrow_mut();
        let cache = shelf.cache.get_or_insert_with(waker);
        shelf.clock += 1;
        let clock = shelf.clock;
        for (_, photo) in shelf.photos.iter_mut().filter(|((page, _), _)| *page == self.page) {
            photo.made.iter_mut().for_each(|made| made.shown = false);
        }
        for sight in in_sight(&self.sights) {
            let Some(size) = sight.size else { continue };
            let want = Want::new(size, sight.cover);
            let photo = shelf.photos.entry((self.page, sight.source.clone())).or_default();
            if photo.problem.is_some() {
                continue;
            }
            if let Some(made) = photo.made.iter_mut().find(|made| made.want == want) {
                (made.shown, made.used) = (true, clock);
                continue;
            }
            // Under a key of its own: what a file holds may have changed.
            shelf.asked += 1;
            let mut key = [0; 32];
            key[..8].copy_from_slice(&shelf.asked.to_le_bytes());
            let fit = if want.cover { SurfaceFit::Fill } else { SurfaceFit::Fit };
            let size = [want.width as f32, want.height as f32];
            let (image, slot) = cache.reserve_keyed_resized_with_limits(key, size, 1.0, fit, limits());
            let pending = Some((slot, Job::new(jobs)));
            photo.made.push(Made { want, image, pending, shown: true, used: clock });
        }
        // What nobody waits for any more is not worth finishing.
        for photo in shelf.photos.values_mut() {
            photo.made.retain(|made| made.shown || made.pending.is_none());
        }
        shelf.photos.retain(|_, photo| !photo.made.is_empty() || photo.problem.is_some());
        shelf.make_room(KEPT);
        for sight in self.sights.values_mut().filter(|sight| sight.wanted() && !sight.told) {
            let Some(photo) = shelf.photos.get(&(self.page, sight.source.clone())) else { continue };
            let event = match (&photo.problem, photo.natural) {
                (Some(problem), _) => Some((sight.on_error, json!({ "type": "error", "message": problem }))),
                (None, Some([width, height])) if photo.made.iter().any(|made| made.pending.is_none()) => {
                    Some((sight.on_load, json!({ "type": "load", "width": width, "height": height })))
                }
                _ => None,
            };
            if let Some((handler, event)) = event {
                sight.told = true;
                handler.into_iter().for_each(|handler| session.happened(handler, event.clone()));
            }
        }
        let busy = |photo: &Photo| photo.made.iter().filter(|made| matches!(made.pending, Some((None, _)))).count();
        let mut free = at_once().saturating_sub(shelf.photos.values().map(busy).sum());
        let mut begun = Vec::new();
        for sight in in_sight(&self.sights) {
            if free == 0 {
                break;
            }
            let Some(photo) = shelf.photos.get_mut(&(self.page, sight.source.clone())) else { continue };
            for made in &mut photo.made {
                if free > 0
                    && let Some((slot, _)) = &mut made.pending
                    && let Some(slot) = slot.take()
                {
                    free -= 1;
                    begun.push(Begun { source: sight.source.clone(), slot });
                }
            }
        }
        begun
    }

    /// The decoder is done with one of them, or several.
    fn finish(&mut self) -> Vec<String> {
        let shelf = &mut *self.shelf.borrow_mut();
        let mut problems = Vec::new();
        for ((page, source), photo) in &mut shelf.photos {
            for made in photo.made.iter_mut().filter(|made| made.pending.is_some()) {
                if let Some(error) = made.image.error() {
                    made.pending = None;
                    photo.problem.get_or_insert_with(|| error.to_string());
                    if *page == self.page {
                        problems.push(format!("picture {}: {error}", source.path));
                    }
                } else if made.image.is_ready() {
                    made.pending = None;
                }
            }
            if photo.problem.is_some() {
                photo.made.clear();
            }
        }
        problems
    }
}

impl Sight {
    fn wanted(&self) -> bool {
        self.seen || self.near.is_some()
    }

    /// Those in sight from the top of the page, then the nearest.
    fn order(&self) -> (bool, f32) {
        if self.seen { (false, self.top) } else { (true, self.near.unwrap_or(f32::MAX)) }
    }
}

fn in_sight(sights: &HashMap<u32, Sight>) -> Vec<&Sight> {
    let mut wanted: Vec<&Sight> = sights.values().filter(|sight| sight.wanted()).collect();
    wanted.sort_by(|a, b| {
        let ((a, x), (b, y)) = (a.order(), b.order());
        a.cmp(&b).then(x.total_cmp(&y))
    });
    wanted
}

impl Shelf {
    /// Lets go of those not seen for the longest time.
    fn make_room(&mut self, limit: usize) {
        let sizes = |photo: &Photo| photo.made.iter().map(|made| made.image.decoded_bytes()).sum::<usize>();
        let mut total: usize = self.photos.values().map(sizes).sum();
        if total <= limit {
            return;
        }
        let hidden = self.photos.values().flat_map(|photo| &photo.made).filter(|made| !made.shown);
        let mut oldest: Vec<(u64, usize)> = hidden.map(|made| (made.used, made.image.decoded_bytes())).collect();
        oldest.sort_unstable();
        let mut until = 0;
        for (used, size) in oldest {
            if total <= limit {
                break;
            }
            (total, until) = (total - size, used);
        }
        for photo in self.photos.values_mut() {
            photo.made.retain(|made| made.shown || made.used > until);
        }
        self.photos.retain(|_, photo| !photo.made.is_empty() || photo.problem.is_some());
    }
}

fn limits() -> ImageLimits {
    ImageLimits::new()
        .with_max_encoded_bytes(MOST_BYTES)
        .with_max_source_side(LONGEST_SIDE)
        .with_max_source_pixels(MOST_PIXELS)
        .with_stream_animations_over(KEPT_MOVING)
}

pub fn is_cover(node: &Node) -> bool {
    use sctoolbox_plugins::style::Fit;
    !matches!(node.style.as_ref().and_then(|style| style.fit), None | Some(Fit::Contain))
}

/// How large the picture is, from its header alone.
fn natural(bytes: &[u8]) -> Result<[u32; 2], HostError> {
    if bytes.starts_with(b"GIF8") {
        return Err(unreadable(bytes));
    }
    let (about, format) = probe_raster_with_format(bytes, limits()).map_err(HostError::failed)?;
    if !matches!(format, RasterFormat::Png | RasterFormat::Jpeg | RasterFormat::Webp | RasterFormat::Bmp) {
        return Err(HostError::invalid("neither PNG, JPEG, WebP nor BMP"));
    }
    Ok(about.upright_size.unwrap_or(about.encoded_size))
}

/// The file, and how large the picture in it is.
fn read(session: &Session, source: &Source, slot: &ImageSlot) -> Result<(Vec<u8>, [u32; 2]), HostError> {
    let gone = || HostError::new(ErrorKind::Cancelled, "out of sight");
    if !slot.is_wanted() {
        return Err(gone());
    }
    let file = session.open_file(&source.args())?;
    let size = file.metadata().map_err(HostError::failed)?.len();
    let large = || HostError::new(ErrorKind::Limit, format!("a picture's file has {} MB at most", MOST_BYTES >> 20));
    if size > MOST_BYTES {
        return Err(large());
    }
    let mut bytes = Vec::with_capacity(size as usize);
    let mut file = file.take(MOST_BYTES + 1);
    // In parts, as a slow disk shouldn't read for nobody.
    while (&mut file).take(4 << 20).read_to_end(&mut bytes).map_err(HostError::failed)? > 0 {
        if !slot.is_wanted() {
            return Err(gone());
        }
    }
    if bytes.len() as u64 > MOST_BYTES {
        return Err(large());
    }
    let natural = natural(&bytes)?;
    Ok((bytes, natural))
}

/// Where the page says it wants to know of what comes near.
pub fn nearby() -> IntersectionSpec {
    IntersectionSpec::new().root_margin([AHEAD, 0.0, AHEAD, 0.0])
}

impl Open {
    fn photo(&mut self, node: u32, change: impl FnOnce(&mut Sight) -> bool) -> bool {
        self.photos.sights.get_mut(&node).is_some_and(change)
    }
}

impl Main {
    /// One of them came into sight or left it.
    pub fn photo_seen(&mut self, id: &str, node: u32, seen: bool, [_, top, width, height]: [f32; 4], tx: &mut Tx) {
        let scale = tx.scale();
        let Some(open) = self.plugins.open.get_mut(id) else { return tx.live_only() };
        let changed = open.photo(node, |sight| {
            if seen {
                (sight.size, sight.top) = (Some((width * scale, height * scale)), top);
            }
            std::mem::replace(&mut sight.seen, seen) != seen
        });
        if changed {
            self.plugin_photos(id);
        }
        // What is there already is drawn; what isn't says so when it comes.
        tx.live_only();
    }

    pub fn photo_sized(&mut self, id: &str, node: u32, size: (f32, f32), tx: &Tx) {
        let size = (size.0 * tx.scale(), size.1 * tx.scale());
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        if open.photo(node, |sight| sight.size.replace(size) != Some(size) && sight.wanted()) {
            self.plugin_photos(id);
        }
    }

    /// Begins with what its page waits for.
    pub fn plugin_photos(&mut self, id: &str) {
        let Some(handle) = self.handle.clone() else { return };
        let Some(open) = self.plugins.open.get_mut(id).filter(|open| !open.photos.is_empty()) else { return };
        let session = open.session.clone();
        open.photos.near(&open.lists.iter().map(|(key, list)| (key.clone(), list.shown.clone())).collect());
        for Begun { source, slot } in open.photos.settle(|| cache(&handle), &self.jobs, &session) {
            let (handle, id, session) = (handle.clone(), id.to_string(), session.clone());
            std::thread::spawn(move || {
                match read(&session, &source, &slot) {
                    Ok((bytes, natural)) => {
                        handle.update(move |app: &mut Main, _| app.photo_read(&id, &session, &source, Ok(natural)));
                        slot.load(bytes);
                    }
                    Err(error) => handle.update(move |app: &mut Main, _| {
                        app.photo_read(&id, &session, &source, Err(error));
                        // Without it the picture fails as well, and says only that.
                        drop(slot);
                    }),
                }
            });
        }
    }

    fn photo_read(&mut self, id: &str, session: &Arc<Session>, source: &Source, natural: Result<[u32; 2], HostError>) {
        let open = self.plugins.open.get_mut(id).filter(|open| Arc::ptr_eq(&open.session, session));
        let Some(open) = open else { return };
        {
            let mut shelf = open.photos.shelf.borrow_mut();
            let Some(photo) = shelf.photos.get_mut(&(open.photos.page, source.clone())) else { return };
            match natural {
                Ok(natural) => photo.natural = Some(natural),
                Err(error) if error.kind == ErrorKind::Cancelled => {}
                Err(error) => {
                    photo.problem = Some(error.to_string());
                    photo.made.clear();
                    session.warn(format!("picture {}: {error}", source.path));
                }
            }
        }
        self.plugin_photos(id);
    }

    /// The decoder finished something.
    fn photos_made(&mut self) {
        let mut ids: Vec<String> = Vec::new();
        for (id, open) in &mut self.plugins.open {
            open.arrived();
            if !open.photos.is_empty() {
                open.photos.finish().into_iter().for_each(|problem| open.session.warn(problem));
                ids.push(id.clone());
            }
        }
        ids.iter().for_each(|id| self.plugin_photos(id));
    }
}

pub fn cache(handle: &Handle) -> ImageCache {
    let handle = handle.clone();
    ImageCache::new(Arc::new(move || handle.update(|app: &mut Main, _| app.photos_made())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(kind: &str, id: u32, props: Json, children: Vec<Node>) -> Node {
        let props = Arc::new(props.as_object().unwrap().clone().into_iter().collect());
        let children = children.into_iter().map(Arc::new).collect();
        let mut node = Node::default();
        (node.id, node.kind, node.props, node.children) = (id, kind.into(), props, children);
        node
    }

    fn photo(id: u32) -> Node {
        let source = json!({ "scope": "game", "path": format!("{id}.jpg"), "modified": 5 });
        node("image", id, json!({ "source": source }), vec![])
    }

    /// Only its header.
    fn bmp(width: i32, height: i32) -> Vec<u8> {
        let mut bytes = b"BM".to_vec();
        for part in [1 << 20, 0, 54, 40, width, height] {
            bytes.extend(part.to_le_bytes());
        }
        bytes.extend([1, 0, 24, 0]);
        bytes.resize(54, 0);
        bytes
    }

    fn made(cache: &ImageCache, number: u8, side: u32, used: u64, shown: bool) -> ((u64, Source), Photo) {
        let size = [side as f32; 2];
        let (image, slot) =
            cache.reserve_keyed_resized_with_limits([number; 32], size, 1.0, SurfaceFit::Fill, limits());
        let mut bytes = bmp(side as i32, side as i32);
        bytes.resize(54 + (side * 3).next_multiple_of(4) as usize * side as usize, number);
        slot.unwrap().load(bytes);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !image.is_ready() {
            assert!(image.error().is_none() && std::time::Instant::now() < end, "{:?}", image.error());
            std::thread::yield_now();
        }
        let want = Want::new((side as f32, side as f32), true);
        let source = Source { scope: "game".into(), path: number.to_string(), modified: 0 };
        ((1, source), Photo { made: vec![Made { want, image, pending: None, shown, used }], ..Photo::default() })
    }

    #[test]
    fn a_size_has_few_steps_and_is_never_too_small() {
        for side in [17.0, 300.0, 498.0, 1920.0, 3840.0] {
            let want = Want::new((side, side), false);
            assert!(want.width as f32 >= side * 0.99 && (want.width as f32) < side * 1.21, "{side} {want:?}");
        }
        let of = |width| Want::new((width, 200.0), true);
        assert!(of(450.0) == of(500.0) && of(500.0) != of(600.0));
        assert_eq!(of(1e6).width, LARGEST_SHOWN);
    }

    #[test]
    fn a_header_says_what_is_not_decoded() {
        assert_eq!(natural(&bmp(3840, 2160)).unwrap(), [3840, 2160]);
        for bytes in
            [bmp(10_000, 10_000), bmp(20_000, 10), b"GIF89a\x01\0\x01\0\0\0\0;".to_vec(), b"<svg/>".to_vec(), vec![]]
        {
            assert!(natural(&bytes).is_err(), "{:?}", natural(&bytes));
        }
    }

    /// The user's are made no larger than they are shown, the plugin's are as they are.
    #[test]
    fn animations_move_wherever_they_are_from() {
        let moving = include_bytes!("../../samples/moving.webp").to_vec();
        let (ready, made) = std::sync::mpsc::channel();
        let cache = ImageCache::new(Arc::new(move || ready.send(()).unwrap_or_default()));
        let wait = |image: &Image| {
            while !image.is_ready() && image.error().is_none() {
                made.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            }
            (image.is_animated(), image.size())
        };
        let (image, slot) = cache.reserve_keyed_resized_with_limits([1; 32], [48.0; 2], 1.0, SurfaceFit::Fit, limits());
        slot.unwrap().load(moving.clone());
        assert_eq!(wait(&image), (true, Some([48, 32])));

        let photos = Shelves::default().page();
        assert_eq!(wait(&photos.animation(|| cache, moving.clone())), (true, Some([96, 64])));
        let broken = photos.animation(|| unreachable!(), moving[..40].to_vec());
        assert!(!wait(&broken).0 && broken.error().is_some());
        assert!(natural(b"GIF89a").unwrap_err().message.contains("animated WebP"));
    }

    #[test]
    fn rows_near_those_in_sight_come_after_them() {
        let list = node(
            "list",
            1,
            json!({ "key": "shots", "count": 40, "first": 2, "heights": 100.0 }),
            (0..20).map(|row| node("view", 100 + row, json!({}), vec![photo(row)])).collect(),
        );
        let mut photos = Shelves::default().page();
        photos.follow(&node("view", 0, json!({}), vec![photo(50), list]));
        // Rows 8 to 10, which are children 6 to 8.
        photos.near(&HashMap::from([("shots".into(), 8..11)]));
        let sight = photos.sights.get_mut(&7).unwrap();
        (sight.seen, sight.top) = (true, 30.0);
        let order: Vec<String> = in_sight(&photos.sights).iter().map(|sight| sight.source.path.clone()).collect();
        assert_eq!(order[0], "7.jpg");
        assert_eq!(order.len(), 3 + 5 + 5, "{order:?}");
        assert!(order[1..3].contains(&"6.jpg".into()) && order[1..3].contains(&"8.jpg".into()), "{order:?}");
        assert!(order[11..].contains(&"1.jpg".into()) && order[11..].contains(&"13.jpg".into()), "{order:?}");
        // One that left the page is forgotten.
        photos.follow(&node("view", 0, json!({}), vec![photo(50)]));
        assert!(photos.sights.len() == 1 && in_sight(&photos.sights).is_empty());
    }

    #[test]
    fn the_least_used_go_first_and_those_in_sight_never() {
        let cache = ImageCache::new(Arc::new(|| ()));
        let mut shelf = Shelf::default();
        for (number, used, shown) in [(1, 1, true), (2, 2, false), (3, 3, false), (4, 4, false)] {
            shelf.photos.extend([made(&cache, number, 64, used, shown)]);
        }
        let one = shelf.photos.values().next().unwrap().made[0].image.decoded_bytes();
        assert!(one >= 64 * 64 * 3, "{one}");
        let left = |shelf: &Shelf| {
            let mut left: Vec<String> = shelf.photos.keys().map(|(_, source)| source.path.clone()).collect();
            left.sort();
            left.concat()
        };
        shelf.make_room(4 * one);
        assert_eq!(left(&shelf), "1234");
        shelf.make_room(3 * one);
        assert_eq!(left(&shelf), "134");
        shelf.make_room(0);
        assert_eq!(left(&shelf), "1");
    }

    #[test]
    fn nobody_waits_for_what_left_the_page() {
        let cache = ImageCache::new(Arc::new(|| ()));
        let (image, slot) = cache.reserve_keyed_resized_with_limits([1; 32], [8.0; 2], 1.0, SurfaceFit::Fit, limits());
        let slot = slot.unwrap();
        assert!(slot.is_wanted());
        drop(image);
        assert!(!slot.is_wanted());
    }
}
