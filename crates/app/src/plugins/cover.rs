//! What a plugin shows of itself in the list and in the catalogue: its icon in
//! colour and a picture of its page.

use super::window::{raster, vector};
use crate::state::Main;
use rune::{El, Icon, Pixels, SurfaceFit, Tx, el};
use sctoolbox_plugins::Channel;
use sctoolbox_plugins::catalogue::{Picture, Release};
use sctoolbox_plugins::package::Package;
use sctoolbox_plugins::pictures::Raster;
use sctoolbox_ui::widgets::medallion;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};

/// The height of a picture of the page is its width by this.
pub const SHAPE: f32 = 9.0 / 16.0;
/// A card is never wider than this, a little more than two that just don't fit.
const WIDTH: f32 = 480.0;
/// In the dialogs; smaller on the cards.
const ICON: f32 = 48.0;

#[derive(Clone, Default)]
pub struct Cover {
    pub icon: Option<Pixels>,
    pub screenshot: Option<Pixels>,
}

impl Cover {
    /// `glyph` stands in for an icon that isn't there.
    pub fn icon(&self, glyph: &'static Icon, size: f32) -> El {
        match &self.icon {
            Some(pixels) => el().size(size, size).shrink_by(0.0).pixels_fit(pixels, SurfaceFit::Fit),
            None => medallion(glyph, size).shrink_by(0.0),
        }
    }
}

#[derive(Default)]
pub struct Covers {
    /// Of packages that are here, by their place in memory: a changed one is
    /// another. As long as it is known here, no other gets its place.
    here: HashMap<usize, (Weak<Package>, Cover)>,
    /// Of releases, by the hash of each picture; `None` until it came.
    net: HashMap<String, Option<Pixels>>,
    wanted: VecDeque<(Picture, Size)>,
}

/// In pixels of the screen.
type Size = (u32, u32);

fn at(package: &Arc<Package>) -> usize {
    Arc::as_ptr(package).addr()
}

impl Covers {
    pub fn of(&self, package: &Arc<Package>) -> Cover {
        self.here.get(&at(package)).map(|(_, cover)| cover.clone()).unwrap_or_default()
    }

    pub fn offered(&self, release: &Release) -> Cover {
        let find = |picture: &Picture| self.net.get(&picture.sha512)?.clone();
        Cover { icon: find(&release.icon_file), screenshot: find(&release.screenshot) }
    }
}

fn sizes(scale: f32) -> (Size, Size) {
    let pixels = |points: f32| (points * scale).ceil() as u32;
    ((pixels(ICON), pixels(ICON)), (pixels(WIDTH), pixels(WIDTH * SHAPE)))
}

fn show(bytes: &[u8], size: Size) -> Option<Pixels> {
    let picture = vector(bytes, size.0).or_else(|| raster(bytes))?;
    let Raster { width, height, rgba } = filled(&picture, size);
    Some(Pixels::from_rgba(width, height, rgba))
}

impl Main {
    /// Those of what is installed, and of what came with the app and isn't.
    pub fn load_covers(&mut self, tx: &mut Tx) {
        let plugins = &mut self.plugins;
        let packages = plugins.items.iter().filter_map(|item| item.package.clone());
        let packages: Vec<Arc<Package>> = packages.chain(plugins.removed.iter().cloned()).collect();
        plugins.covers.here.retain(|at, _| packages.iter().any(|package| self::at(package) == *at));
        let new: Vec<_> =
            packages.into_iter().filter(|package| !plugins.covers.here.contains_key(&at(package))).collect();
        if new.is_empty() {
            return;
        }
        // Not again while they are read.
        plugins
            .covers
            .here
            .extend(new.iter().map(|package| (at(package), (Arc::downgrade(package), Cover::default()))));
        let (icon, screenshot) = sizes(tx.scale());
        for package in new {
            // With the package: its place is the key.
            let read = move || {
                let icon = package.icon().and_then(|bytes| show(&bytes, icon));
                let screenshot = package.screenshot().and_then(|bytes| show(&bytes, screenshot));
                (package, Cover { icon, screenshot })
            };
            self.run(read, |app, (package, cover), _| {
                app.plugins.covers.here.entry(at(&package)).and_modify(|(_, own)| *own = cover);
            });
        }
    }

    /// Those of what a channel offers, the first ones first.
    pub fn load_offered_covers(&mut self, channel: Channel, tx: &mut Tx) {
        const AT_ONCE: usize = 4;
        let Some(super::Fetched::Ready(catalogue)) = self.plugins.catalogues.get(&channel) else { return };
        let (icon, screenshot) = sizes(tx.scale());
        let pictures = catalogue
            .all()
            .into_iter()
            .flat_map(|release| [(release.icon_file.clone(), icon), (release.screenshot.clone(), screenshot)]);
        let pictures: Vec<_> = pictures.collect();
        let Covers { net, wanted, .. } = &mut self.plugins.covers;
        let idle = wanted.is_empty();
        for picture in pictures {
            if !net.contains_key(&picture.0.sha512) {
                net.insert(picture.0.sha512.clone(), None);
                wanted.push_back(picture);
            }
        }
        if idle {
            (0..AT_ONCE).for_each(|_| self.next_cover());
        }
    }

    fn next_cover(&mut self) {
        let Some(store) = self.plugins.store.clone() else { return };
        let Some((picture, size)) = self.plugins.covers.wanted.pop_front() else { return };
        let hash = picture.sha512.clone();
        let fetch = move || match store.offered_picture(&picture) {
            Ok(bytes) => Some(show(&bytes, size)),
            Err(error) => {
                tracing::warn!(file = picture.file, "a plugin's picture: {error}");
                None
            }
        };
        self.run(fetch, |app, pixels, _| {
            let net = &mut app.plugins.covers.net;
            // One that didn't come is asked for again the next time.
            match pixels {
                Some(pixels) => drop(net.insert(hash, pixels)),
                None => drop(net.remove(&hash)),
            }
            app.next_cover();
        });
    }
}

/// The middle of a picture in the wanted shape, and not larger than wanted: a
/// graphics card that makes it much smaller leaves out every other line.
fn filled(picture: &Raster, (width, height): Size) -> Raster {
    let (from, to) = ((picture.width as f32, picture.height as f32), (width as f32, height as f32));
    let scale = (to.0 / from.0).max(to.1 / from.1);
    let part = (to.0 / scale, to.1 / scale);
    let corner = ((from.0 - part.0) / 2.0, (from.1 - part.1) / 2.0);
    let (width, height) = if scale < 1.0 { (width, height) } else { (part.0.round() as u32, part.1.round() as u32) };
    // What each point takes of a line of the picture.
    let shares = |count: u32, start: f32, length: f32, most: u32| -> Vec<Vec<(usize, f32)>> {
        let step = length / count as f32;
        let share = |i: u32| {
            let (a, b) = (start + i as f32 * step, start + (i + 1) as f32 * step);
            let first = a.floor().max(0.0) as u32;
            let last = (b.ceil() as u32).min(most).max(first + 1);
            let cover = move |x: u32| ((b.min((x + 1) as f32) - a.max(x as f32)).max(0.0)) / step;
            (first..last.min(most)).map(|x| (x as usize, cover(x))).collect()
        };
        (0..count).map(share).collect()
    };
    let (across, down) =
        (shares(width, corner.0, part.0, picture.width), shares(height, corner.1, part.1, picture.height));
    // Colours count by how much of them is to be seen.
    let line = |y: usize| -> Vec<[f32; 4]> {
        let row = &picture.rgba[y * picture.width as usize * 4..][..picture.width as usize * 4];
        let point = |shares: &Vec<(usize, f32)>| {
            let mut sum = [0.0; 4];
            for (x, share) in shares {
                let alpha = f32::from(row[x * 4 + 3]) / 255.0 * share;
                (0..3).for_each(|c| sum[c] += f32::from(row[x * 4 + c]) * alpha);
                sum[3] += alpha;
            }
            sum
        };
        across.iter().map(point).collect()
    };
    let mut lines: HashMap<usize, Vec<[f32; 4]>> = HashMap::new();
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for shares in &down {
        let first = shares.first().map_or(0, |(y, _)| *y);
        lines.retain(|y, _| *y >= first);
        for (y, _) in shares {
            lines.entry(*y).or_insert_with(|| line(*y));
        }
        let mut sums = vec![[0.0; 4]; width as usize];
        for (y, share) in shares {
            for (sum, point) in sums.iter_mut().zip(&lines[y]) {
                (0..4).for_each(|c| sum[c] += point[c] * share);
            }
        }
        for sum in sums {
            let colour = |c: usize| if sum[3] > 0.0 { (sum[c] / sum[3]).round() as u8 } else { 0 };
            rgba.extend([colour(0), colour(1), colour(2), (sum[3] * 255.0).round() as u8]);
        }
    }
    Raster { width, height, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(width: u32, height: u32, point: impl Fn(u32, u32) -> [u8; 4]) -> Raster {
        let all = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        Raster { width, height, rgba: all.flat_map(|(x, y)| point(x, y)).collect() }
    }

    #[test]
    fn a_large_picture_is_cut_to_its_shape_and_made_smaller() {
        // Black and white in turn, between red sides that don't fit.
        let picture = points(60, 20, |x, y| match x {
            10..50 if (x + y) % 2 == 0 => [255, 255, 255, 255],
            10..50 => [0, 0, 0, 255],
            _ => [255, 0, 0, 255],
        });
        let small = filled(&picture, (20, 10));
        assert_eq!((small.width, small.height), (20, 10));
        assert!(small.rgba.chunks(4).all(|point| point == [128, 128, 128, 255]), "{:?}", &small.rgba[..8]);
    }

    #[test]
    fn what_isnt_there_gives_no_colour() {
        let picture = points(4, 4, |x, _| if x % 2 == 0 { [200, 100, 50, 255] } else { [0, 0, 0, 0] });
        let small = filled(&picture, (2, 2));
        assert!(small.rgba.chunks(4).all(|point| point == [200, 100, 50, 128]), "{:?}", small.rgba);
    }

    #[test]
    #[ignore = "a measurement"]
    fn how_long_it_takes() {
        let bytes = std::fs::read(std::env::var("PICTURE").unwrap()).unwrap();
        let start = std::time::Instant::now();
        let picture = raster(&bytes).unwrap();
        let read = start.elapsed();
        filled(&picture, (480, 270));
        println!("read {read:?}, all {:?}", start.elapsed());
    }

    #[test]
    fn a_small_picture_stays_as_it_is() {
        let picture = points(8, 8, |x, y| [x as u8, y as u8, 7, 255]);
        let same = filled(&picture, (100, 100));
        assert_eq!((same.width, same.rgba == picture.rgba), (8, true));
    }
}
