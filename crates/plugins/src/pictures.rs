//! Pictures from the net on a plugin's page: fetched from the hosts its
//! manifest names, kept on disk, and made ready for drawing. All of it away
//! from the threads of the app and of the plugin.

use crate::module::HostError;
use crate::native::{Http, Request, follow, plugin_data};
use serde_json::Value as Json;
use sha2::{Digest, Sha512};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use url::Url;

const MAX_BYTES: u64 = 16 << 20;
/// On disk, for each plugin.
const MAX_KEPT: u64 = 64 << 20;
/// Then it is fetched again; where that fails, the old one is still shown.
const FRESH: Duration = Duration::from_secs(7 * 24 * 3600);
const WORKERS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Raster,
    Svg,
}

impl Kind {
    /// By what it is: a name or a server's word for it counts for nothing.
    pub fn of(bytes: &[u8]) -> Option<Self> {
        let raster = bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            || bytes.starts_with(b"\xff\xd8\xff")
            || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"));
        if raster {
            return Some(Self::Raster);
        }
        let start = std::str::from_utf8(bytes).ok()?.trim_start_matches('\u{feff}').trim_start();
        let is_svg = start.starts_with("<svg") || (start.starts_with('<') && start.contains("<svg"));
        is_svg.then_some(Self::Svg)
    }
}

/// Whether it is a WebP of several pictures.
pub fn is_moving(bytes: &[u8]) -> bool {
    const ANIMATED: u8 = 2;
    bytes.starts_with(b"RIFF")
        && bytes.get(8..16) == Some(b"WEBPVP8X")
        && bytes.get(20).is_some_and(|flags| flags & ANIMATED != 0)
}

/// For what [`Kind::of`] doesn't know.
pub fn unreadable(bytes: &[u8]) -> HostError {
    if bytes.starts_with(b"GIF8") {
        let other =
            "GIF isn't supported. Use an animated WebP, which is much smaller: ffmpeg -i in.gif -loop 0 out.webp";
        return HostError::invalid(other);
    }
    HostError::failed("neither PNG, JPEG, WebP nor SVG")
}

type Job = Box<dyn FnOnce() + Send>;

pub(crate) struct Pictures {
    http: Arc<dyn Http>,
    data: PathBuf,
    queue: Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    jobs: Vec<Job>,
    workers: usize,
}

impl Pictures {
    pub fn new(http: Arc<dyn Http>, data: PathBuf) -> Arc<Self> {
        Arc::new(Self { http, data, queue: Mutex::default() })
    }

    /// Does `job` soon, the newest first: what just came into sight.
    pub fn soon(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.jobs.push(Box::new(job));
        if queue.workers == WORKERS {
            return;
        }
        queue.workers += 1;
        let own = self.clone();
        std::thread::spawn(move || {
            loop {
                let job = {
                    let mut queue = own.queue.lock().unwrap_or_else(PoisonError::into_inner);
                    match queue.jobs.pop() {
                        Some(job) => job,
                        None => {
                            queue.workers -= 1;
                            return;
                        }
                    }
                };
                // A picture that breaks its decoder is a picture less.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            }
        });
    }

    /// `grants` are the plugin's for `net.fetch`.
    pub fn get(&self, plugin: &str, url: &str, grants: &[Json]) -> Result<Vec<u8>, HostError> {
        let url = Url::parse(url).map_err(|error| HostError::invalid(error.to_string()))?;
        // Also for what is on disk.
        crate::native::host_allowed(&url, grants)?;
        let folder = plugin_data(&self.data, plugin).join("pictures");
        let name: String = Sha512::digest(url.as_str()).iter().take(24).map(|byte| format!("{byte:02x}")).collect();
        let file = folder.join(name);
        let age = file.metadata().and_then(|about| about.modified()).ok();
        let age = age.and_then(|time| SystemTime::now().duration_since(time).ok());
        let kept = || std::fs::read(&file).ok().filter(|bytes| Kind::of(bytes).is_some());
        if let Some(bytes) = age.filter(|age| *age < FRESH).and_then(|_| kept()) {
            return Ok(bytes);
        }
        match self.fetch(url, grants) {
            Ok(bytes) => {
                if let Err(error) = keep(&folder, &file, &bytes) {
                    tracing::warn!(%error, plugin, "a picture not kept");
                }
                Ok(bytes)
            }
            Err(error) => kept().ok_or(error),
        }
    }

    fn fetch(&self, url: Url, grants: &[Json]) -> Result<Vec<u8>, HostError> {
        let request = Request { url, post: false, headers: Vec::new(), body: String::new(), limit: MAX_BYTES };
        let (_, answer) = follow(&*self.http, request, grants)?;
        if answer.status != 200 {
            return Err(HostError::failed(format!("the server answered {}", answer.status)));
        }
        if Kind::of(&answer.body).is_none() {
            return Err(unreadable(&answer.body));
        }
        Ok(answer.body)
    }
}

/// Written in one step; the oldest make room.
fn keep(folder: &Path, file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    let part = file.with_extension(format!("{:?}.part", std::thread::current().id()));
    std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, file)).inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })?;
    let mut kept: Vec<(SystemTime, u64, PathBuf)> = std::fs::read_dir(folder)?
        .flatten()
        .filter_map(|entry| {
            let about = entry.metadata().ok()?;
            Some((about.modified().ok()?, about.len(), entry.path()))
        })
        .collect();
    kept.sort();
    let mut total: u64 = kept.iter().map(|(_, size, _)| size).sum();
    for (_, size, path) in kept {
        if total <= MAX_KEPT {
            break;
        }
        if path != file && std::fs::remove_file(path).is_ok() {
            total -= size;
        }
    }
    Ok(())
}

/// RGBA, not multiplied by its alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Raster {
    /// No side longer than `most`: each new pixel is the mean of those it
    /// stands for.
    pub fn within(self, most: u32) -> Self {
        let longest = self.width.max(self.height);
        if longest <= most || most == 0 {
            return self;
        }
        let scaled = |side: u32| ((u64::from(side) * u64::from(most) / u64::from(longest)) as u32).max(1);
        let (width, height) = (scaled(self.width), scaled(self.height));
        let span = |i: u32, new: u32, old: u32| {
            let at = |i: u32| (u64::from(i) * u64::from(old) / u64::from(new)) as usize;
            at(i)..at(i + 1).max(at(i) + 1)
        };
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let (mut sum, mut count) = ([0u64; 4], 0);
                for row in span(y, height, self.height) {
                    for column in span(x, width, self.width) {
                        let at = (row * self.width as usize + column) * 4;
                        let alpha = u64::from(self.rgba[at + 3]);
                        for (sum, value) in sum.iter_mut().zip(&self.rgba[at..at + 3]) {
                            *sum += u64::from(*value) * alpha;
                        }
                        (sum[3], count) = (sum[3] + alpha, count + 1);
                    }
                }
                let alpha = sum[3].max(1);
                rgba.extend([sum[0] / alpha, sum[1] / alpha, sum[2] / alpha, sum[3] / count].map(|value| value as u8));
            }
        }
        Self { width, height, rgba }
    }

    /// Out of focus; `share` is how far, as a part of its height. It is made
    /// small first, which nobody sees afterwards and costs next to nothing.
    pub fn blurred(self, share: f32) -> Self {
        let small = self.within(256);
        let (width, height) = (small.width as usize, small.height as usize);
        // Three boxes are close to a bell curve of this width.
        let radius = (share * height as f32).round().clamp(1.0, 128.0) as usize;
        let mut lanes: Vec<[f32; 4]> = (small.rgba.as_chunks::<4>().0.iter())
            .map(|pixel| {
                let alpha = f32::from(pixel[3]) / 255.0;
                [f32::from(pixel[0]) * alpha, f32::from(pixel[1]) * alpha, f32::from(pixel[2]) * alpha, alpha]
            })
            .collect();
        for _ in 0..3 {
            for row in 0..height {
                smooth(&mut lanes, row * width, 1, width, radius);
            }
            for column in 0..width {
                smooth(&mut lanes, column, width, height, radius);
            }
        }
        let pixel = |[r, g, b, a]: [f32; 4]| {
            let whole = |value: f32| (value / a.max(1e-4)).round().clamp(0.0, 255.0) as u8;
            [whole(r), whole(g), whole(b), (a * 255.0).round() as u8]
        };
        let rgba = lanes.into_iter().flat_map(pixel).collect();
        Self { rgba, ..small }
    }
}

/// The mean of `radius` on both sides, along `count` pixels; past the ends the
/// last one goes on.
fn smooth(lanes: &mut [[f32; 4]], start: usize, step: usize, count: usize, radius: usize) {
    let line: Vec<[f32; 4]> = (0..count).map(|i| lanes[start + i * step]).collect();
    let at = |i: isize| line[i.clamp(0, count as isize - 1) as usize];
    let radius = radius as isize;
    let mut sum = [0.0; 4];
    for pixel in (-radius..=radius).map(at) {
        (0..4).for_each(|i| sum[i] += pixel[i]);
    }
    let size = (2 * radius + 1) as f32;
    for i in 0..count {
        lanes[start + i * step] = sum.map(|value| value / size);
        let (next, last) = (at(i as isize + radius + 1), at(i as isize - radius));
        (0..4).for_each(|c| sum[c] += next[c] - last[c]);
    }
}

#[cfg(all(test, feature = "testing"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::module::ErrorKind;
    use crate::testing::FakeWeb;
    use serde_json::json;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    #[test]
    fn only_from_named_hosts_and_kept_on_disk() {
        let (web, folder) = (Arc::new(FakeWeb::default()), tempfile::tempdir().unwrap());
        web.put("https://a.example.org/x", PNG);
        web.put("https://a.example.org/page", "<html>");
        web.put("https://b.example.org/x", PNG);
        web.redirect("https://a.example.org/moved", "/x");
        web.redirect("https://a.example.org/out", "https://b.example.org/x");
        let pictures = Pictures::new(web.clone(), folder.path().into());
        let grants = [json!({ "hosts": ["a.example.org"] })];
        let get = |url: &str| pictures.get("test", url, &grants).map_err(|error| error.kind);
        assert_eq!(get("https://a.example.org/x").unwrap(), PNG);
        assert_eq!(get("https://a.example.org/moved").unwrap(), PNG);
        assert_eq!(get("https://a.example.org/page"), Err(ErrorKind::Failed));
        assert_eq!(get("https://a.example.org/none"), Err(ErrorKind::Failed));
        for denied in ["https://b.example.org/x", "https://a.example.org/out", "http://a.example.org/x"] {
            assert_eq!(get(denied), Err(ErrorKind::Denied), "{denied}");
        }
        // Without the net, and only for who may.
        web.0.lock().unwrap().clear();
        assert_eq!(get("https://a.example.org/x").unwrap(), PNG);
        assert!(pictures.get("test", "https://a.example.org/x", &[]).is_err());
        assert!(pictures.get("other", "https://a.example.org/x", &grants).is_err());
    }

    #[test]
    fn an_old_one_is_better_than_none() {
        let (web, folder) = (Arc::new(FakeWeb::default()), tempfile::tempdir().unwrap());
        let (url, grants) = ("https://a.example.org/x", [json!({ "hosts": ["a.example.org"] })]);
        web.put(url, PNG);
        let pictures = Pictures::new(web.clone(), folder.path().into());
        pictures.get("test", url, &grants).unwrap();
        let kept = std::fs::read_dir(plugin_data(folder.path(), "test").join("pictures")).unwrap().next().unwrap();
        let file = std::fs::File::options().write(true).open(kept.unwrap().path()).unwrap();
        file.set_modified(SystemTime::now() - 2 * FRESH).unwrap();
        web.put(url, [PNG, b"new"].concat());
        assert!(pictures.get("test", url, &grants).unwrap().ends_with(b"new"));
        file.set_modified(SystemTime::now() - 2 * FRESH).unwrap();
        web.0.lock().unwrap().clear();
        assert!(pictures.get("test", url, &grants).unwrap().ends_with(b"new"));
    }

    #[test]
    fn what_moves_and_what_is_refused() {
        let webp = |flags: u8| [&b"RIFF\x10\0\0\0WEBPVP8X\x0a\0\0\0"[..], &[flags, 0, 0, 0]].concat();
        assert!(
            is_moving(&webp(0x12)) && !is_moving(&webp(0x10)) && !is_moving(b"RIFF1234WEBPVP8 ") && !is_moving(PNG)
        );
        assert!(unreadable(b"GIF89a").message.contains("animated WebP"));
    }

    #[test]
    fn known_by_its_content() {
        assert_eq!(Kind::of(PNG), Some(Kind::Raster));
        assert_eq!(Kind::of(b"RIFF1234WEBPVP8 "), Some(Kind::Raster));
        assert_eq!(Kind::of(b"\xef\xbb\xbf <?xml version='1.0'?><svg/>"), Some(Kind::Svg));
        for other in [&b"GIF89a"[..], b"<html></html>", b"", b"\xff\xfe"] {
            assert_eq!(Kind::of(other), None);
        }
    }

    #[test]
    fn smaller_and_out_of_focus() {
        let rgba = (0..800 * 400).flat_map(|i| if i % 800 < 400 { [200, 0, 0, 255] } else { [0, 0, 200, 255] });
        let picture = Raster { width: 800, height: 400, rgba: rgba.collect() };
        let small = picture.clone().within(100);
        assert_eq!((small.width, small.height, small.rgba.len()), (100, 50, 100 * 50 * 4));
        assert_eq!((&small.rgba[..4], &small.rgba[99 * 4..100 * 4]), (&[200, 0, 0, 255][..], &[0, 0, 200, 255][..]));
        assert_eq!(small.clone().within(100), small);
        let soft = picture.blurred(0.05);
        let middle = &soft.rgba[(64 * 256 + 128) * 4..][..4];
        assert!((80..120).contains(&middle[0]) && (80..120).contains(&middle[2]), "{middle:?}");
        assert_eq!(&soft.rgba[..4], [200, 0, 0, 255]);
        // Transparent pixels have no colour to give.
        let clear = Raster { width: 2, height: 1, rgba: vec![255, 255, 255, 0, 10, 20, 30, 255] };
        assert_eq!(clear.within(1).rgba, [10, 20, 30, 127]);
    }
}
