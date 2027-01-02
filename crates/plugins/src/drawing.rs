//! What a script draws with, whichever language it is in: the pictures of its
//! canvases, and what those take from the package.

use crate::canvas::{self, Letters, Metrics, Shelf, Source, Style};
use crate::fonts;
use crate::package::Package;
use crate::session::{Shared, lock};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

pub(crate) struct Drawing {
    pub package: Arc<Package>,
    pub shared: Arc<Shared>,
    pub metrics: Arc<Metrics>,
    pub shelf: Mutex<Shelf>,
}

impl Drawing {
    /// Its width and height.
    pub fn image(&self, id: u32, asset: &str) -> Result<(u32, u32), String> {
        let file = self.package.asset(asset).map_err(|error| format!("the image {asset:?}: {error}"))?;
        let other = || format!("{asset:?} is neither PNG, JPEG nor WebP");
        let (width, height) = canvas::image_size(&file).ok_or_else(other)?;
        lock(&self.shelf).image(id, width, height, Source::Asset(asset.into()))?;
        // Read before it is drawn.
        lock(&self.shared.images).push(asset.into());
        (self.shared.wake)();
        Ok((width, height))
    }

    /// One that the script fills itself: see [`Self::write`].
    pub fn bitmap(&self, id: u32, width: u32, height: u32) -> Result<(), String> {
        lock(&self.shelf).image(id, width, height, Source::Live(Arc::default()))
    }

    /// Its next picture, shown wherever the bitmap was drawn.
    pub fn write(&self, id: u32, rgba: &[u8]) -> Result<(), String> {
        let live = lock(&self.shelf).live(id, rgba.len())?;
        live.write(rgba);
        Ok(())
    }

    pub fn image_gone(&self, id: u32) {
        lock(&self.shelf).close(id);
    }

    /// `first`: what the canvas had is gone.
    pub fn path(&self, canvas: &str, id: u32, words: &[u8], first: bool) -> Result<(), String> {
        lock(&self.shelf).path(canvas, id, words, first)
    }

    pub fn picture(&self, canvas: &str, words: &[u8], texts: &str) -> Result<(), String> {
        let picture = canvas::read(canvas, words, texts, &lock(&self.shelf), &self.metrics)?;
        let mut pictures = lock(&self.shared.pictures);
        let others = pictures.iter().filter(|(id, _)| *id != canvas).map(|(_, other)| other.size);
        if others.sum::<usize>() + picture.size > canvas::MAX_SIZE {
            return Err("the page's canvases have too many shapes".into());
        }
        pictures.insert(canvas.into(), Arc::new(picture));
        drop(pictures);
        (self.shared.wake)();
        Ok(())
    }

    pub fn picture_gone(&self, canvas: &str) {
        lock(&self.shared.pictures).remove(canvas);
    }

    /// `width ascent descent above below`.
    pub fn measure(&self, text: &str, size: f32, bold: bool, letters: f64) -> [f32; 5] {
        self.metrics.measure(text, Style { size, bold, letters: Letters::of(letters) })
    }

    /// See `Letters::of`.
    pub fn font(&self, asset: &str) -> f64 {
        let found = fonts::load(&self.package, asset).map_err(|problem| self.shared.log(problem));
        found.map_or(0.0, |at| (at + 2) as f64)
    }

    /// An event once the page was drawn.
    pub fn animate(&self) {
        self.shared.wants_frame.store(true, Ordering::Release);
    }
}
