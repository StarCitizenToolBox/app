//! Unpacking to disk.

use super::preview::dds_base;
use super::{Archive, Item, Kind};
use crate::files;
use crate::sound::SoundForm;
use anyhow::{Context, Result, bail};
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Before each file.
#[derive(Debug, Clone, Copy)]
pub struct Progress<'a> {
    pub done: usize,
    pub total: usize,
    /// The path in the archive of the file that is next.
    pub path: &'a str,
}

#[derive(Debug, Default)]
pub struct Extracted {
    pub written: usize,
    /// Path in the archive and what went wrong; the others were still unpacked.
    pub failed: Vec<(String, anyhow::Error)>,
    pub cancelled: bool,
}

/// How [`Archive::extract_converted`] writes files.
#[derive(Clone, Copy, Debug, Default)]
pub struct Converted {
    /// All in one folder.
    pub flat: bool,
    pub sounds: SoundForm,
}

impl Archive {
    /// The files among these and below the folders among these, each once.
    pub fn files_of(&self, items: &[Item]) -> Vec<u32> {
        let mut files = BTreeSet::new();
        for &item in items {
            match item {
                Item::File(file) => _ = files.insert(file),
                Item::Dir(dir) => files.extend(self.below(dir).1.iter().map(|&(_, file)| file)),
            }
        }
        files.into_iter().collect()
    }

    /// Unpacks files and folders under `target`, each at its path in the
    /// archive or, if `flat`, all in one folder, over what is there. Fails when
    /// the target takes no files at all. Off the UI thread.
    pub fn extract(
        &self,
        items: &[Item],
        target: &Path,
        flat: bool,
        cancel: &AtomicBool,
        progress: impl FnMut(Progress),
    ) -> Result<Extracted> {
        let jobs = self.files_of(items).into_iter().map(|file| (file, self.entry(file).name.clone())).collect();
        let jobs = if flat { flattened(jobs) } else { jobs };
        self.write_each(jobs, target, cancel, |file| self.read_raw(file).map(Some), progress)
    }

    /// The same, but what [`Self::usual_form`] has a form for goes through
    /// `convert`, which gives `None` once it is cancelled. The parts of a split
    /// texture make one picture.
    pub fn extract_converted(
        &self,
        items: &[Item],
        target: &Path,
        form: Converted,
        cancel: &AtomicBool,
        convert: impl Fn(u32) -> Result<Option<Vec<u8>>>,
        progress: impl FnMut(Progress),
    ) -> Result<Extracted> {
        // What each picture, model or sound is made of, by the path it gets.
        let mut taken: HashMap<String, String> = HashMap::new();
        let mut jobs = Vec::new();
        let all = self.files_of(items);
        // What stays as it is keeps its name.
        for file in all.iter().filter(|file| self.usual_form(**file, form.sounds).is_none()) {
            let own = &self.entry(*file).name;
            taken.insert(own.to_lowercase(), own.clone());
        }
        for file in all {
            let own = &self.entry(file).name;
            let Some(suffix) = self.usual_form(file, form.sounds) else {
                jobs.push((file, own.clone()));
                continue;
            };
            let whole = dds_base(own).unwrap_or(own);
            let path = format!("{}.{suffix}", without_suffix(whole));
            match taken.get(&path.to_lowercase()) {
                Some(other) if other.eq_ignore_ascii_case(whole) => {}
                // Another one of this name, such as `hull.tif` beside `hull.dds`.
                Some(_) => {
                    let path = format!("{whole}.{suffix}");
                    // The parts of a texture are one here as well.
                    if taken.insert(path.to_lowercase(), whole.to_string()).is_none_or(|other| other != whole) {
                        jobs.push((file, path));
                    }
                }
                None => {
                    taken.insert(path.to_lowercase(), whole.to_string());
                    jobs.push((file, path));
                }
            }
        }
        let jobs = if form.flat { flattened(jobs) } else { jobs };
        let content = |file| {
            if self.usual_form(file, form.sounds).is_some() { convert(file) } else { self.read_raw(file).map(Some) }
        };
        self.write_each(jobs, target, cancel, content, progress)
    }

    /// The suffix of what other programs open, where the file isn't that itself:
    /// a picture as PNG, a model as GLB, a sound as `sounds` says.
    pub fn usual_form(&self, file: u32, sounds: SoundForm) -> Option<&'static str> {
        let path = &self.entry(file).name;
        match Kind::of(path) {
            Kind::Image if !path.to_ascii_lowercase().ends_with(".png") => Some("png"),
            // Some only mark a place.
            Kind::Model => self.model_size(file).map(|_| "glb"),
            Kind::Audio => Some(sounds.suffix()),
            _ => None,
        }
    }

    /// The name it gets in its usual form.
    pub fn usual_name(&self, file: u32, sounds: SoundForm) -> Option<String> {
        let path = &self.entry(file).name;
        let name = path.rsplit('\\').next().unwrap_or(path);
        let form = self.usual_form(file, sounds)?;
        Some(format!("{}.{form}", without_suffix(dds_base(name).unwrap_or(name))))
    }

    fn write_each(
        &self,
        jobs: Vec<(u32, String)>,
        target: &Path,
        cancel: &AtomicBool,
        content: impl Fn(u32) -> Result<Option<Vec<u8>>>,
        mut progress: impl FnMut(Progress),
    ) -> Result<Extracted> {
        let mut result = Extracted::default();
        for (done, (file, to)) in jobs.iter().enumerate() {
            if cancel.load(Relaxed) {
                result.cancelled = true;
                break;
            }
            let path = &self.entry(*file).name;
            progress(Progress { done, total: jobs.len(), path });
            let written = content(*file).and_then(|data| match data {
                Some(data) => write_below(target, to, &data).map(|()| true),
                None => Ok(false),
            });
            match written {
                Ok(true) => result.written += 1,
                Ok(false) => {
                    result.cancelled = true;
                    break;
                }
                Err(error) if hopeless(&error, result.written) => return Err(error),
                Err(error) => result.failed.push((path.clone(), error)),
            }
        }
        Ok(result)
    }

    /// Writes one file to the given place.
    pub fn save(&self, file: u32, path: &Path) -> Result<()> {
        let data = self.read_raw(file)?;
        files::write_atomic(path, &data).with_context(|| format!("writing {}", path.display()))
    }

    /// A picture, such as a texture the game splits, as a PNG.
    pub fn png(&self, file: u32) -> Result<Vec<u8>> {
        let image = self.image(file)?;
        png(image.width(), image.height(), &image)
    }
}

/// `rgba` is not multiplied by its alpha.
pub fn png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    PngEncoder::new(&mut png).write_image(rgba, width, height, ExtendedColorType::Rgba8)?;
    Ok(png)
}

/// `to` is a path as in the archive.
fn write_below(target: &Path, to: &str, data: &[u8]) -> Result<()> {
    let path = target.join(relative(to)?);
    // Half a file is none: the disk may be full.
    files::write_whole(&path, data).with_context(|| format!("writing {}", path.display()))
}

/// Without the folders; what then has a name twice gets a number.
pub(super) fn flattened(jobs: Vec<(u32, String)>) -> Vec<(u32, String)> {
    let mut taken = HashSet::new();
    let mut name = |path: String| {
        let name = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_owned();
        let (stem, suffix) = name.split_at(name.find('.').filter(|dot| *dot > 0).unwrap_or(name.len()));
        let numbered = (2..).map(|number| format!("{stem} ({number}){suffix}"));
        // Windows makes no difference between capital and small letters.
        std::iter::once(name.clone()).chain(numbered).find(|name| taken.insert(name.to_lowercase())).unwrap_or_default()
    };
    jobs.into_iter().map(|(file, path)| (file, name(path))).collect()
}

fn without_suffix(path: &str) -> &str {
    path.rsplit_once('.').map_or(path, |(name, _)| name)
}

/// Whether the files after this one would fail as well.
fn hopeless(error: &anyhow::Error, written: usize) -> bool {
    match error.downcast_ref::<std::io::Error>().map(std::io::Error::kind) {
        Some(ErrorKind::StorageFull) => true,
        Some(ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem) => written == 0,
        _ => false,
    }
}

/// Names Windows keeps for devices, with any suffix.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    let numbered = |kind| stem.strip_prefix(kind).is_some_and(|n| n.len() == 1 && ("1"..="9").contains(&n));
    matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT")
}

/// A path from the archive as one below the target folder. What Windows does
/// not allow in names becomes `_`, which also disarms `C:` and streams.
pub(super) fn relative(path: &str) -> Result<PathBuf> {
    let mut relative = PathBuf::new();
    for part in path.split(['\\', '/']) {
        if matches!(part, "" | "." | "..") {
            bail!("unsafe path in the archive: {path}");
        }
        let mut part = part.replace(|c: char| c.is_control() || r#"<>:"|?*"#.contains(c), "_");
        if part.ends_with(['.', ' ']) || is_device(&part) {
            part.push('_');
        }
        relative.push(part);
    }
    Ok(relative)
}
