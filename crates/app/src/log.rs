//! The log: one file for the run and one for the run before it.

use crate::edition;
use anyhow::{Context, Result};
use sctoolbox_core::settings;
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::Mutex;
use tracing::level_filters::LevelFilter;

pub fn path() -> Option<PathBuf> {
    Some(settings::folder()?.join("logs/sctoolbox.log"))
}

/// Writes what the program reports into the file. Without one it still runs.
pub fn start() {
    if let Err(error) = create() {
        eprintln!("no log: {error:#}");
    }
}

fn create() -> Result<()> {
    let path = path().context("no folder for this user's data")?;
    fs::create_dir_all(path.parent().context("no folder")?)?;
    if path.exists() {
        fs::rename(&path, path.with_extension("old.log"))?;
    }
    let file = Mutex::new(File::create(&path)?);
    let log = tracing_subscriber::fmt().with_ansi(false).with_max_level(LevelFilter::INFO).with_writer(file);
    log.try_init().map_err(anyhow::Error::from_boxed)?;
    let edition = if edition::is_store() { "MSE" } else { "DEV" };
    tracing::info!(version = env!("CARGO_PKG_VERSION"), edition, system = std::env::consts::OS, "started");
    Ok(())
}
