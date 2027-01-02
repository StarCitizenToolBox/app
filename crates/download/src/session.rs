//! librqbit's saved session: `session.json` and a `.torrent` for each of its
//! torrents. The v3 app's (`downloader/rqbit-session`) has the same form, which
//! is how its unfinished downloads are picked up.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct Saved {
    pub torrent: Vec<u8>,
    pub folder: PathBuf,
    pub trackers: Vec<String>,
    pub paused: bool,
    /// How much of it was there: 0 to 1, or 0 if that isn't known.
    pub done: f64,
}

#[derive(Deserialize)]
struct Session {
    torrents: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
struct Entry {
    info_hash: String,
    output_folder: PathBuf,
    #[serde(default)]
    trackers: Vec<String>,
    #[serde(default)]
    is_paused: bool,
}

/// Every torrent saved in `folder`. Only reads; what can't be read is left out.
pub fn read(folder: &Path) -> Vec<Saved> {
    let Ok(json) = std::fs::read(folder.join("session.json")) else { return Vec::new() };
    let session: Session = match serde_json::from_slice(&json) {
        Ok(session) => session,
        Err(error) => {
            tracing::warn!(%error, folder = %folder.display(), "saved downloads not read");
            return Vec::new();
        }
    };
    let saved = session.torrents.into_values().filter_map(|entry| {
        let torrent = torrent(folder, &entry.info_hash)?;
        // A bit for each piece.
        let pieces = std::fs::read(pieces(folder, &entry.info_hash)).unwrap_or_default();
        let have: u32 = pieces.iter().map(|byte| byte.count_ones()).sum();
        let done = f64::from(have) / (pieces.len().max(1) * 8) as f64;
        Some(Saved { torrent, folder: entry.output_folder, trackers: entry.trackers, paused: entry.is_paused, done })
    });
    saved.collect()
}

/// Whether torrents are paused at the next start.
pub fn pause(folder: &Path, hashes: &[String], paused: bool) -> std::io::Result<()> {
    change(folder, hashes, |entry| {
        entry["is_paused"] = paused.into();
        true
    })
}

/// Takes torrents out of the session, with what it knows of them. Their files
/// stay as they are.
pub fn take_out(folder: &Path, hashes: &[String]) -> std::io::Result<()> {
    change(folder, hashes, |_| false)?;
    for hash in hashes {
        let _ = std::fs::remove_file(folder.join(format!("{hash}.torrent")));
        forget_pieces(folder, hash);
    }
    Ok(())
}

/// Has a torrent's files read in full at the next start.
pub fn forget_pieces(folder: &Path, hash: &str) {
    let _ = std::fs::remove_file(pieces(folder, hash));
}

/// Whether it is known which pieces are there. Otherwise all is read.
pub fn has_pieces(folder: &Path, hash: &str) -> bool {
    pieces(folder, hash).is_file()
}

/// Of a torrent whose `.torrent` was found, so `hash` names a file.
fn pieces(folder: &Path, hash: &str) -> PathBuf {
    folder.join(format!("{}.bitv", hash.to_ascii_lowercase()))
}

/// Changes the entries of `hashes`, and drops those for which `keep` is false.
/// Without a session, or with a damaged one, nothing goes on anyway.
fn change(
    folder: &Path,
    hashes: &[String],
    mut keep: impl FnMut(&mut serde_json::Value) -> bool,
) -> std::io::Result<()> {
    if hashes.is_empty() {
        return Ok(());
    }
    let path = folder.join("session.json");
    let Ok(json) = std::fs::read(&path) else { return Ok(()) };
    let Ok(mut session) = serde_json::from_slice::<serde_json::Value>(&json) else { return Ok(()) };
    let torrents = session.get_mut("torrents").and_then(|all| all.as_object_mut());
    if let Some(torrents) = torrents {
        let wanted = |own: &str| hashes.iter().any(|hash| hash.eq_ignore_ascii_case(own));
        torrents.retain(|_, entry| !entry["info_hash"].as_str().is_some_and(wanted) || keep(entry));
    }
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    serde_json::to_writer(&mut file, &session)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// The saved `.torrent` of `hash`.
pub fn torrent(folder: &Path, hash: &str) -> Option<Vec<u8>> {
    // From a file: it must name one in this folder.
    let plain = hash.len() == 40 && hash.bytes().all(|c| c.is_ascii_hexdigit());
    let path = folder.join(format!("{}.torrent", hash.to_ascii_lowercase()));
    plain.then(|| mdm_torrent::read_file(&path).ok()).flatten()
}
