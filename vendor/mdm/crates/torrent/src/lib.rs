//! BitTorrent and magnet downloads (D-014): librqbit, pure Rust, behind the few calls the app
//! needs. Read what a torrent holds without starting it, add it with the files and folder the
//! person chose, then watch it (stats, peers, trackers, pieces), pause, resume and remove it.
//! Torrents are named by their info hash (40 hex digits), which the app keeps in its own list.

use librqbit::storage::filesystem::open_files::OpenFiles;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// The library itself, for what this wrapper doesn't cover (making torrents, tests).
pub use librqbit;
/// Protocol encryption (MSE/PE) for peer connections (Torrent settings → Encryption, #2654).
pub use librqbit::EncryptionPolicy as Encryption;
/// The order a torrent's pieces are downloaded in (#39): in order (the file's start first, for
/// playing it while it downloads) or the rarest first.
pub use librqbit::PieceOrder;
use librqbit::api::{Api, TorrentIdOrHash};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, ListenerMode,
    ListenerOptions, Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
};

pub mod authorized_storage;
pub mod blocklist;
mod lookup_log;
mod names;
pub mod public_trackers;
pub mod rename_plugin;
mod tracker_http;
pub mod trackers;
mod watch;
pub use names::{UnsafeName, check as check_names};

/// Check that a single file or folder name (one path component, with no `/` or `\`) is safe to
/// write on this system (`names::check`). When `folder_rules` is true, characters and trailing
/// dots that [`Meta::folder_in`] would otherwise rewrite are also refused so the chosen folder
/// name matches what is created on disk.
pub fn check_single_name(name: &str, folder_rules: bool) -> Result<(), UnsafeName> {
    if folder_rules {
        if name.chars().any(|c| r#":<>"|?*"#.contains(c)) {
            return Err(UnsafeName {
                path: name.to_owned(),
                why: "a character Windows doesn't allow in a name",
            });
        }
        if name.ends_with(['.', ' ']) {
            return Err(UnsafeName {
                path: name.to_owned(),
                why: "a name ending with a dot or a space",
            });
        }
    }
    names::check([[name.to_owned()]])
}

/// Check that a relative file or folder path has no root, prefix, `.` or `..`, and passes
/// [`names::check`] for this system.
pub fn check_relative_path(path: &Path) -> Result<(), UnsafeName> {
    let raw = path.to_string_lossy();
    let has_drive_prefix = raw
        .split(['/', '\\'])
        .next()
        .is_some_and(|first| first.as_bytes().get(1) == Some(&b':'));
    if path.is_absolute()
        || raw.starts_with(['/', '\\'])
        || has_drive_prefix
        || path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(UnsafeName {
            path: raw.into_owned(),
            why: "an empty, `.` or `..` name",
        });
    }
    let parts: Vec<String> = raw.split(['/', '\\']).map(str::to_owned).collect();
    names::check([parts])
}

#[derive(Debug, thiserror::Error)]
pub enum TorrentError {
    #[error("this is not a magnet link or a .torrent file")]
    NotATorrent,
    /// A .torrent whose pieces don't fit its files, or that librqbit can't count (a piece length
    /// of 0, or too large): refused before librqbit reads it (`check_pieces`).
    #[error("this .torrent file is damaged: its pieces don't match its files")]
    BadPieces,
    /// A file name this system can't write safely (`names`, #40): the torrent is refused, nothing
    /// is written.
    #[error("this torrent has a file name that isn't safe to write here: {} ({})", .0.path, .0.why)]
    UnsafeName(UnsafeName),
    #[error("no peer sent the torrent's file list in time")]
    MetadataTimeout,
    #[error("this torrent is not in the list")]
    Unknown,
    #[error("{0}")]
    Engine(String),
}

fn engine(e: impl std::fmt::Display) -> TorrentError {
    TorrentError::Engine(e.to_string())
}

/// The most a .torrent file may be (#40): the largest real ones (a great many files) are a few
/// MB; anything bigger isn't one, and would be read whole into memory.
pub const MAX_TORRENT_FILE: u64 = 10 << 20;

/// A .torrent file from disk, at most `MAX_TORRENT_FILE` (a bigger one: `InvalidData`).
/// Count any trailing bytes towards the limit before dropping them.
pub fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_TORRENT_FILE + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TORRENT_FILE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than a .torrent file can be",
        ));
    }
    bytes.truncate(trackers::torrent_bytes(&bytes).len());
    Ok(bytes)
}

/// The largest piece a torrent may have: many times the largest that tools make (64 or 128 MiB).
/// librqbit counts a piece's 16 KiB blocks and keeps a piece's data whole while it checks it.
const MAX_PIECE_LENGTH: u64 = 512 << 20;

/// The size of the blocks librqbit asks peers for, which it counts (`Lengths`).
const BLOCK: u64 = 16 << 10;

/// Whether a torrent's pieces are ones librqbit can work with: a piece length it can divide by
/// ([`MAX_PIECE_LENGTH`] at most), files whose sizes add up, as many pieces and blocks as its
/// counts hold (`u32`), and exactly one hash for each piece (20 bytes each), so the file's own
/// size bounds how many pieces it can claim. Read before librqbit reads them (`validate`).
fn check_pieces<B: AsRef<[u8]>>(info: &librqbit::TorrentMetaV1Info<B>) -> Result<(), TorrentError> {
    let piece = u64::from(info.piece_length);
    if piece == 0 || piece > MAX_PIECE_LENGTH {
        return Err(TorrentError::BadPieces);
    }
    let total = match (info.length, info.files.as_ref()) {
        (Some(length), None) => Some(length),
        (None, Some(files)) => files
            .iter()
            .try_fold(0u64, |sum, f| sum.checked_add(f.length)),
        // librqbit's own error says which (none, both, an empty list).
        _ => return Ok(()),
    }
    .ok_or(TorrentError::BadPieces)?;
    let pieces = total.div_ceil(piece);
    let blocks = pieces.saturating_mul(piece.div_ceil(BLOCK));
    let hashes = info.pieces.as_ref().len() as u64;
    if pieces > u64::from(u32::MAX) || blocks > u64::from(u32::MAX) || hashes != pieces * 20 {
        return Err(TorrentError::BadPieces);
    }
    Ok(())
}

/// In-memory sources (including saved sessions) need the same boundary as [`read_file`].
fn parse_torrent(torrent: &[u8]) -> Result<librqbit::TorrentMetaV1Borrowed<'_>, TorrentError> {
    librqbit::torrent_from_bytes(trackers::torrent_bytes(torrent))
        .map_err(|_| TorrentError::NotATorrent)
}

type ValidatedInfo<'a> = librqbit::ValidatedTorrentMetaV1Info<librqbit::ByteBuf<'a>>;

/// A torrent's hash and file information, after checking that librqbit can work with its
/// pieces ([`check_pieces`]) and that its names are safe for this system (`names`).
fn check_bytes(torrent: &[u8]) -> Result<(String, ValidatedInfo<'_>), TorrentError> {
    let meta = parse_torrent(torrent)?;
    check_pieces(&meta.info.data)?;
    let info = meta.info.data.validate().map_err(engine)?;
    safe_names(info.iter_file_details())?;
    Ok((meta.info_hash.as_string(), info))
}

/// A magnet link for a .torrent: its hash, its name and its trackers (`trackers::listed`).
pub fn magnet_link(torrent: &[u8]) -> Option<String> {
    let meta = parse_torrent(torrent).ok()?;
    check_pieces(&meta.info.data).ok()?;
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let mut link = format!("magnet:?xt=urn:btih:{}", meta.info_hash.as_string());
    if let Some(name) = meta.info.data.validate().ok()?.name() {
        link.push_str(&format!("&dn={}", enc(&name)));
    }
    for t in trackers::listed(torrent) {
        link.push_str(&format!("&tr={}", enc(&t)));
    }
    Some(link)
}

/// A .torrent's info hash (as [`Meta::info_hash`] has it) without starting a session, or why MDM
/// can't add it: a file still being written is `NotATorrent` until it is whole.
pub fn info_hash_of(torrent: &[u8]) -> Result<String, TorrentError> {
    torrent_hash(torrent)
}

/// Read the safe file list from a saved torrent without starting a session.
pub fn files_from_bytes(torrent: &[u8]) -> Result<Vec<FileEntry>, TorrentError> {
    let (hash, info) = check_bytes(torrent)?;
    let mut entries: Vec<FileEntry> = info
        .iter_file_details()
        .map(|f| FileEntry {
            path: f.filename.to_pathbuf(),
            size: f.len,
            padding: f.attrs().padding,
        })
        .collect();
    rename_plugin::apply_from_memory(&hash, &mut entries);
    Ok(entries)
}

/// librqbit's saved piece map of a torrent, in its session folder: one bit a piece, the first
/// piece in the first byte's highest bit, set once the piece is checked. It is written while the
/// torrent is in the session and stays there when the session stops; removing the torrent from
/// the session removes it.
pub fn piece_map_file(session_dir: &Path, hash: &str) -> PathBuf {
    session_dir.join(format!("{}.bitv", hash.to_ascii_lowercase()))
}

/// What each of a saved torrent's files (as [`files_from_bytes`] lists them, padding included)
/// has of the pieces its piece map (`map`, from [`piece_map_file`]) says are there: the numbers
/// the session shows ([`Stats::file_done`]), for a torrent out of it. None: not a torrent, or a
/// map too short for it.
pub fn file_done_from_map(torrent: &[u8], map: &[u8]) -> Option<Vec<u64>> {
    let (_, info) = check_bytes(torrent).ok()?;
    let sizes: Vec<u64> = info.iter_file_details().map(|f| f.len).collect();
    file_done_of(&sizes, info.lengths().default_piece_length().into(), map)
}

/// [`file_done_from_map`]'s count, for files of `sizes` laid end to end in pieces of
/// `piece_length` bytes (the last one shorter): each file has the bytes of each piece it shares
/// that the map has, as librqbit counts them (`size_of_piece_in_file`). None: no piece size, or a
/// map with fewer bits than the torrent has pieces.
pub fn file_done_of(sizes: &[u64], piece_length: u64, map: &[u8]) -> Option<Vec<u64>> {
    if piece_length == 0 {
        return None;
    }
    let total: u64 = sizes.iter().sum();
    if (map.len() as u64).saturating_mul(8) < total.div_ceil(piece_length) {
        return None;
    }
    let have = |p: u64| map[(p / 8) as usize] & (0x80 >> (p % 8)) != 0;
    let mut start = 0;
    Some(
        sizes
            .iter()
            .map(|&len| {
                let end = start + len;
                let first = start / piece_length;
                let done = (first..end.div_ceil(piece_length))
                    .filter(|&p| have(p))
                    .map(|p| {
                        let piece = p * piece_length;
                        (piece + piece_length).min(end) - piece.max(start)
                    })
                    .sum();
                start = end;
                done
            })
            .collect(),
    )
}

/// Replace `path` with `bytes` through `tmp`, which is flushed to the disk before it takes
/// `path`'s place (#1357): a crash or a power cut then leaves the old file or the new one, never
/// an empty one (a rename can reach the disk before the data it names). Only off the window's
/// thread: a sync can wait on everything else the disk has to write.
fn replace_file(path: &Path, tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let written = std::fs::File::create(tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        mdm_engine::disk::flush(&f)
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(tmp);
        return Err(e);
    }
    std::fs::rename(tmp, path)
}

/// librqbit's list of the torrents it saved, in the session folder (its JSON store).
const SESSION_FILE: &str = "session.json";

/// Whether librqbit can read its saved list: JSON with a `torrents` object (#1357). An empty
/// file (a write cut short by a crash or a power cut) or anything else stops the session from
/// starting, every time.
fn session_list_error(raw: &[u8]) -> Option<String> {
    match serde_json::from_slice::<serde_json::Value>(raw) {
        Err(e) => Some(e.to_string()),
        Ok(doc) if !doc.get("torrents").is_some_and(|t| t.is_object()) => {
            Some("no list of torrents in it".into())
        }
        Ok(_) => None,
    }
}

/// Move a saved list librqbit can't read aside (#1357), kept beside it as
/// `session.json.broken-<seconds since 1970>`, so the session starts with a new one. The list's
/// torrents aren't lost: the app adds each again from its own .torrent when it starts, and its
/// pieces already on disk are found again (their piece map, `<hash>.bitv`, stays where it is).
fn set_aside_broken(db: &Path, len: usize, why: &str) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut aside = db.with_file_name(format!("{SESSION_FILE}.broken-{secs}"));
    let mut n = 1;
    while aside.exists() {
        aside = db.with_file_name(format!("{SESSION_FILE}.broken-{secs}-{n}"));
        n += 1;
    }
    match std::fs::rename(db, &aside) {
        Ok(()) => tracing::warn!(
            "torrents: the saved torrent list {} could not be read ({len} bytes: {why}); kept as \
             {}, and the session starts with a new one. The download list's torrents are added \
             again from MDM's own .torrent copies when they start",
            db.display(),
            aside.display()
        ),
        Err(e) => tracing::warn!(
            "torrents: the saved torrent list {} could not be read ({len} bytes: {why}), nor moved \
             aside ({e})",
            db.display()
        ),
    }
}

/// Before librqbit restores its saved torrents (`session.json` and a `<hash>.torrent` for each,
/// in `dir`), take out the ones the name check refuses, and those saved without their .torrent
/// (whose names it can't check): the app adds those again itself, through `add` and its own
/// copy. The rest keep only the trackers MDM may contact (`trackers`, `proxied`), in the list and
/// in their .torrent; one whose .torrent can't be filtered is taken out as well. Rewritten
/// through a temporary file (`replace_file`). A list librqbit couldn't read is set aside
/// (`set_aside_broken`, #1357); one that can't be opened is left to librqbit, whose error says
/// why.
fn prepare_saved(dir: &Path, proxied: bool) {
    let db = dir.join(SESSION_FILE);
    let Ok(raw) = std::fs::read(&db) else {
        return;
    };
    if let Some(why) = session_list_error(&raw) {
        set_aside_broken(&db, raw.len(), &why);
        return;
    }
    let Ok(mut doc) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return;
    };
    let Some(saved) = doc.get_mut("torrents").and_then(|t| t.as_object_mut()) else {
        return;
    };
    let mut changed = false;
    saved.retain(|_, entry| {
        let Some(hash) = entry.get("info_hash").and_then(|h| h.as_str()) else {
            changed = true;
            return false;
        };
        let hash = hash.to_ascii_lowercase();
        let file = dir.join(format!("{hash}.torrent"));
        let bytes = std::fs::read(&file).ok().filter(|b| check_bytes(b).is_ok());
        let Some(bytes) = bytes else {
            for ext in ["torrent", "bitv"] {
                let _ = std::fs::remove_file(dir.join(format!("{hash}.{ext}")));
            }
            changed = true;
            return false;
        };
        // Its trackers filtered, or it is taken out (the app adds it again through `add`).
        let kept = match trackers::filter_torrent(&bytes, proxied) {
            Some(filtered) if filtered == bytes => true,
            Some(filtered) => {
                let tmp = dir.join(format!("{hash}.torrent.mdm-tmp"));
                replace_file(&file, &tmp, &filtered).is_ok()
            }
            None => false,
        };
        if !kept {
            changed = true;
            return false;
        }
        if let Some(list) = entry.get_mut("trackers").and_then(|t| t.as_array_mut()) {
            let before = list.len();
            list.retain(|t| t.as_str().is_some_and(|t| trackers::allowed(t, proxied)));
            changed |= list.len() != before;
        }
        true
    });
    if !changed {
        return;
    }
    let Ok(out) = serde_json::to_string(&doc) else {
        return;
    };
    let _ = replace_file(&db, &dir.join("session.json.mdm-tmp"), out.as_bytes());
}

/// The torrent's file names checked for this system (`names`); padding files are never written.
fn safe_names<'a, B: AsRef<[u8]> + 'a>(
    files: impl Iterator<Item = librqbit::FileDetails<'a, B>>,
) -> Result<(), TorrentError> {
    names::check(files.filter(|f| !f.attrs().padding).map(|f| {
        f.filename
            .iter_components()
            .map(|part| part.into_owned())
            .collect::<Vec<String>>()
    }))
    .map_err(TorrentError::UnsafeName)
}

/// Where a torrent comes from.
#[derive(Clone, Debug)]
pub enum Source {
    Magnet(String),
    /// The bytes of a .torrent file.
    File(Vec<u8>),
}

impl Source {
    /// A magnet link, or nothing.
    pub fn magnet(text: &str) -> Option<Source> {
        let t = text.trim();
        t.get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"))
            .then(|| Source::Magnet(t.to_owned()))
    }
}

/// One file inside a torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Relative to the torrent's folder.
    pub path: PathBuf,
    pub size: u64,
    /// BEP 47 padding files: never shown, never chosen.
    pub padding: bool,
}

/// A file's priority (#2738): Skip leaves it out (it isn't one of the chosen files); of the
/// others, a higher one's pieces are asked for first (each peer for the highest it has), so
/// Maximum files come before High ones, High before Normal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FilePriority {
    Skip,
    #[default]
    Normal,
    High,
    Maximum,
}

impl FilePriority {
    /// From the highest down, as menus list them.
    pub const ALL: [FilePriority; 4] = [
        FilePriority::Maximum,
        FilePriority::High,
        FilePriority::Normal,
        FilePriority::Skip,
    ];

    /// A chosen file's level as saved and as the engine takes it: Normal 0, High 1, Maximum 2
    /// (Skip has none: the file isn't chosen).
    pub fn level(self) -> u8 {
        match self {
            FilePriority::Skip | FilePriority::Normal => 0,
            FilePriority::High => 1,
            FilePriority::Maximum => 2,
        }
    }

    /// A chosen file's priority from its saved level (an unknown one reads as Maximum, the
    /// highest there is).
    pub fn of_level(level: u8) -> FilePriority {
        match level {
            0 => FilePriority::Normal,
            1 => FilePriority::High,
            _ => FilePriority::Maximum,
        }
    }
}

/// What a torrent holds, before anything is downloaded.
#[derive(Clone, Debug)]
pub struct Meta {
    pub name: String,
    pub info_hash: String,
    pub files: Vec<FileEntry>,
    pub piece_length: u32,
    /// A .torrent file for it (for a magnet: built from the metadata the peers sent), kept by the
    /// app so the torrent can be added again without asking the swarm.
    pub torrent: Vec<u8>,
    /// Peers already met while fetching the metadata.
    pub peers: Vec<SocketAddr>,
}

impl Meta {
    pub fn total(&self) -> u64 {
        self.files
            .iter()
            .filter(|f| !f.padding)
            .map(|f| f.size)
            .sum()
    }

    /// Where its files go when saved in `dir`: a torrent of several files gets its own folder
    /// (named after it), a single file goes straight in.
    pub fn folder_in(&self, dir: &Path) -> PathBuf {
        self.folder_in_with_subfolder(dir, true)
    }

    /// Where files go with the chosen outer-folder policy. Internal paths are kept;
    /// choosing files does not turn a multi-file torrent into a single-file torrent.
    pub fn folder_in_with_subfolder(&self, dir: &Path, create_subfolder: bool) -> PathBuf {
        if create_subfolder && self.files.iter().filter(|f| !f.padding).count() > 1 {
            let name: String = self
                .name
                .chars()
                .map(|c| {
                    if r#"<>:"/\|?*"#.contains(c) || c.is_control() {
                        '_'
                    } else {
                        c
                    }
                })
                .collect();
            let name = name.trim().trim_end_matches(['.', ' ']);
            dir.join(if name.is_empty() {
                &self.info_hash
            } else {
                name
            })
        } else {
            dir.to_owned()
        }
    }

    /// Its files (padding never counts) that already exist where it would write them in `dir`
    /// (`folder_in`). Unticked ones count too: librqbit opens every file of the torrent, and
    /// writes into an unticked one the parts of a piece it shares with a ticked one.
    pub fn existing_in(&self, dir: &Path) -> Vec<PathBuf> {
        self.existing_in_with_subfolder(dir, true)
    }

    /// Existing files at the same layout used for preview and the session's output.
    /// Includes unselected files: pieces shared with selected files may write there.
    pub fn existing_in_with_subfolder(&self, dir: &Path, create_subfolder: bool) -> Vec<PathBuf> {
        let base = self.folder_in_with_subfolder(dir, create_subfolder);
        self.files
            .iter()
            .filter(|f| !f.padding)
            .map(|f| base.join(&f.path))
            .filter(|p| p.exists())
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Checking the pieces already on disk.
    Checking,
    Downloading,
    /// Everything chosen is there (it may still share).
    Finished,
    Paused,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    pub phase: Phase,
    /// Bytes read and verified so far while the session is initializing or rechecking.
    pub checked: Option<u64>,
    /// Bytes of the chosen files that are there and checked.
    pub done: u64,
    /// Bytes of the chosen files.
    pub total: u64,
    pub uploaded: u64,
    /// Bytes received from peers since it last started (0 while paused; it starts again at 0
    /// each time it resumes).
    pub fetched: u64,
    /// Bytes/s.
    pub down_speed: f64,
    pub up_speed: f64,
    /// Per file, bytes there (same order as `Meta::files`).
    pub file_done: Vec<u64>,
    pub peers_live: usize,
    /// Those of them with the whole torrent (seeds), connected now; the rest are still
    /// downloading it (#2738).
    pub seeds_live: usize,
    pub peers_seen: usize,
    /// Other peers with the whole torrent (seeds) as far as MDM knows (#2746): the larger of
    /// the seeds its trackers count (the middle of their recent counts, less this computer
    /// once finished) and the addresses seen with every piece since it started.
    pub other_seeds: u32,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub addr: String,
    pub client: Option<String>,
    /// Bytes received from it so far.
    pub fetched: u64,
    pub uploaded: u64,
    /// "tcp" or "utp".
    pub kind: Option<String>,
    /// The connection is encrypted (#2654).
    pub encrypted: bool,
    /// It connected to this computer (#2738); not said of an address MDM connected to as well.
    pub incoming: bool,
}

/// A torrent's web seed (#2155) and how it is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSeed {
    pub url: String,
    /// Bytes fetched from it whose pieces passed their check.
    pub fetched: u64,
    /// A piece is being fetched from it now.
    pub busy: bool,
    /// Why it was dropped (a piece that failed its check, a server that keeps failing).
    pub error: Option<String>,
}

/// A torrent's peers, trackers and pieces (the progress window's tabs), as last read
/// ([`Torrents::seen_swarm`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Swarm {
    pub peers: Vec<Peer>,
    /// Its web seeds (#2155), while it runs.
    pub web_seeds: Vec<WebSeed>,
    pub trackers: Vec<String>,
    /// Which pieces are there (empty while it isn't checked yet).
    pub pieces: Vec<bool>,
}

/// How the session runs (#40: each of these is the person's to choose, Torrent settings).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// App storage must use ownership-checked handles, including restored sessions.
    pub require_authorization: bool,
    /// How many of the torrents' files may be open at once, in a budget of this session's
    /// own; None (the app): the process's budget, sized from the system's limit.
    pub open_files: Option<usize>,
    /// Where librqbit keeps its resume data and DHT nodes (in our data folder, portable-aware).
    pub state_dir: PathBuf,
    /// Accept connections from peers (better speed; Windows may ask about the firewall once).
    pub listen: bool,
    /// Ask the router (UPnP) to forward the listening port.
    pub upnp: bool,
    /// The port to listen on; None: one picked at each start.
    pub port: Option<u16>,
    /// The address to listen on; None: every address of the computer (IPv4 and IPv6), as
    /// BitTorrent clients do. Tests and test tools set 127.0.0.1: a listener on every address
    /// makes Windows Firewall ask about each new program (each new test build is one).
    pub listen_ip: Option<std::net::IpAddr>,
    /// uTP (#1384): BitTorrent over UDP beside TCP, for the many peers that take only uTP.
    /// librqbit's uTP socket is the listener's, so it is there only while the session listens
    /// (`listen`, and no proxy: SOCKS5 carries TCP only), for outgoing connections too.
    pub utp: bool,
    /// The DHT: finding peers without trackers.
    pub dht: bool,
    /// Local peer discovery (LSD): it tells the local network which torrents this computer has.
    pub lsd: bool,
    /// A `socks5://` (or `socks5h://`) proxy for peers and HTTP trackers. librqbit sends DHT,
    /// LSD, UDP trackers, UPnP and incoming connections around it, so with a proxy those are off
    /// and UDP trackers dropped (`trackers`).
    pub proxy: Option<String>,
    /// Options → Proxy / Socks says "No proxy/socks" (#2730): without `proxy`, HTTP trackers
    /// are asked directly, around the system's and the environment's proxy (which their client
    /// takes otherwise, as reqwest does).
    pub direct: bool,
    /// A blocklist MDM converted (`blocklist::convert`, P2P lines): peers in it are refused.
    pub blocklist: Option<PathBuf>,
    /// Peers banned by hand (#2738, Peers tab → Ban): never connected to, whoever names them,
    /// and refused when they connect (with the blocklist's ranges, from the session's start;
    /// [`Torrents::set_banned`] changes the rest at once).
    pub banned: Vec<IpAddr>,
    /// Tests: no trackers, local peers only, everything on loopback; no DHT unless
    /// `dht_bootstrap` names its nodes.
    pub offline: bool,
    /// Test copies only (the app's off-screen copies, `MDM_LAB_PEERS`): peers on this computer
    /// that a magnet link's look-up asks too, as a `.torrent`'s add does (the local test swarm).
    /// Empty otherwise.
    pub lab_peers: Vec<SocketAddr>,
    /// The DHT's first nodes (`host:port`); None: librqbit's own (public routers). Tests and test
    /// tools name nodes on loopback.
    pub dht_bootstrap: Option<Vec<String>>,
    /// Tests: UDP trackers on this computer or the local network are sent to as well. Off (always,
    /// outside tests): only those on the internet (`udp_tracker_filter`).
    pub local_udp_trackers: bool,
    /// Options → Proxy / Socks → Network adapter (#35, #143): what holds every socket of the
    /// session to the adapter. UPnP and local peer discovery are off then: they speak to the
    /// local network, not through the adapter.
    pub bind: Option<Bind>,
    /// Protocol encryption for peer connections, TCP and uTP, both ways (#2654):
    /// [`Torrents::set_encryption`] changes it while the session runs.
    pub encryption: Encryption,
    /// Tests and off-screen test copies: web seeds on this computer (127.0.0.1, ::1) are used
    /// too. Off: only those on the internet, as for trackers (#40).
    pub local_web_seeds: bool,
}

/// Whether a web seed (a torrent's `url-list`, a magnet's `ws=`, #2155) may be fetched from:
/// HTTP(S) on the internet, as a tracker a torrent names (`trackers::allowed`), so a torrent
/// can't make MDM send requests into the network it sits in; with `local`, this computer's
/// loopback too (tests). The session's HTTP client keeps the same rule for the addresses a
/// name leads to and for redirects (`tracker_http`).
fn web_seed_allowed(url: &url::Url, proxied: bool, local: bool) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let loopback = match url.host() {
        Some(url::Host::Ipv4(a)) => a.is_loopback(),
        Some(url::Host::Ipv6(a)) => a.is_loopback(),
        _ => false,
    };
    (local && loopback) || trackers::allowed(url.as_str(), proxied)
}

/// The blocklist the session reads: `cfg.blocklist` with the peers banned by hand
/// (`Config::banned`) after its ranges, written beside the session (`banned.p2p`), so they are
/// refused when they connect too. None banned (or that file can't be written): the blocklist
/// as it is.
fn with_banned(cfg: &Config) -> Option<PathBuf> {
    if cfg.banned.is_empty() {
        return cfg.blocklist.clone();
    }
    let mut text = cfg
        .blocklist
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for ip in &cfg.banned {
        text.push_str(&format!("banned:{ip}-{ip}\n"));
    }
    let out = cfg.state_dir.join(BANNED_FILE);
    match std::fs::create_dir_all(&cfg.state_dir).and_then(|()| std::fs::write(&out, text)) {
        Ok(()) => Some(out),
        Err(_) => cfg.blocklist.clone(),
    }
}

/// The blocklist with the peers banned by hand ([`with_banned`]), in the session's folder.
pub const BANNED_FILE: &str = "banned.p2p";

/// The most peers named for one torrent (Add peers, a magnet's `x.pe`) kept in a session.
const MAX_NAMED_PEERS: usize = 200;

/// How a session is held to the chosen network adapter (`Config::bind`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bind {
    /// Linux and macOS: its device (librqbit's `bind_device_name`: SO_BINDTODEVICE,
    /// IP_BOUND_IF), and whether it has IPv4 only.
    Device { name: String, v4_only: bool },
    /// Windows: its address (librqbit's `bind_ip`). Windows sends a packet only through the
    /// adapter that has its source address (strong host model), so a socket bound to it can't
    /// leave another way; when the address is gone, nothing is sent. One family: IPv4 when the
    /// adapter has it (IPv6 peers are then skipped), else IPv6.
    Address(std::net::IpAddr),
}

impl Bind {
    /// How a session binds to `route` (#35, #143): `Ok(None)` for [`mdm_engine::Route::Any`],
    /// or `Err(adapter_label)` when the chosen adapter is gone or has no usable address.
    pub fn for_route(route: &mdm_engine::Route) -> Result<Option<Bind>, String> {
        match route {
            mdm_engine::Route::Any => Ok(None),
            mdm_engine::Route::Down { label } => Err(label.clone()),
            // Windows: its address (strong host model, see mdm_engine::net); IPv4 when it has one.
            #[cfg(windows)]
            mdm_engine::Route::Bound(b) => {
                b.v4.map(std::net::IpAddr::V4)
                    .or(b.v6.map(std::net::IpAddr::V6))
                    .map(|ip| Some(Bind::Address(ip)))
                    .ok_or_else(|| b.label.clone())
            }
            // Linux and macOS: its device.
            #[cfg(not(windows))]
            mdm_engine::Route::Bound(b) => Ok(Some(Bind::Device {
                name: b.name.clone(),
                v4_only: b.v6.is_none(),
            })),
        }
    }

    fn v4_only(&self) -> bool {
        match self {
            Bind::Device { v4_only, .. } => *v4_only,
            Bind::Address(ip) => ip.is_ipv4(),
        }
    }
}

impl Config {
    /// Everything on, as BitTorrent clients usually are; no proxy, no blocklist.
    pub fn new(state_dir: PathBuf) -> Config {
        Config {
            // Storage opens only the files MDM hands over; a session that has no grant to give
            // (the command line's throwaway one, the examples) turns this off itself.
            require_authorization: true,
            open_files: None,
            state_dir,
            listen: true,
            upnp: true,
            port: None,
            listen_ip: None,
            utp: true,
            dht: true,
            lsd: true,
            proxy: None,
            direct: false,
            blocklist: None,
            banned: Vec::new(),
            offline: false,
            lab_peers: Vec::new(),
            dht_bootstrap: None,
            local_udp_trackers: false,
            bind: None,
            // Encrypted when the peer can, plain otherwise, as other clients do by default.
            encryption: Encryption::Prefer,
            local_web_seeds: false,
        }
    }
}

/// A magnet's metadata lookup as it goes (`Torrents::metadata`), shared with whoever shows the
/// wait (#92): the sources asked, the peers they gave, and how many answered.
#[derive(Default)]
pub struct Lookup {
    engine: Arc<librqbit::MetadataProgress>,
    trackers: AtomicUsize,
    dht_on: AtomicBool,
    dht: OnceLock<librqbit::dht::Dht>,
}

/// What a lookup has got so far (`Lookup::status`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LookupStatus {
    /// The trackers asked (those MDM may contact, `trackers`).
    pub trackers: usize,
    /// Whether the DHT is asked (Torrent settings, no proxy).
    pub dht: bool,
    /// The nodes the DHT knows now: few or none means it can't reach the network.
    pub dht_nodes: usize,
    /// Peer addresses each source gave (repeats included).
    pub from_trackers: usize,
    pub from_dht: usize,
    pub from_lsd: usize,
    /// Different peers asked for the file list.
    pub peers: usize,
    /// Peers that answered.
    pub connected: usize,
    /// Peers given up on.
    pub failed: usize,
    /// Trackers that answered at least once, and those that only failed so far: the others
    /// haven't answered yet.
    pub trackers_answered: usize,
    pub trackers_failed: usize,
    /// Peers whose turn to be asked came.
    pub tried: usize,
    /// Peers that failed, asked once more after the network changed.
    pub asked_again: usize,
    /// Peers tried and connected over each transport; through a proxy, only `proxy`.
    pub tcp: Tries,
    pub utp: Tries,
    pub proxy: Tries,
    /// `failed` by reason, as `librqbit::PeerFailure::ALL` lists them.
    pub failures: [usize; librqbit::PeerFailure::ALL.len()],
}

/// Peers tried and connected over one transport ([`LookupStatus`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tries {
    pub tried: usize,
    pub connected: usize,
}

impl Lookup {
    pub fn status(&self) -> LookupStatus {
        let e = &self.engine;
        let n = |c: &AtomicUsize| c.load(Ordering::Relaxed);
        let over = |c: &librqbit::TransportCounts| Tries {
            tried: n(&c.tried),
            connected: n(&c.connected),
        };
        let (trackers_answered, trackers_failed) = e.trackers();
        LookupStatus {
            trackers: n(&self.trackers),
            dht: self.dht_on.load(Ordering::Relaxed),
            dht_nodes: self.dht.get().map_or(0, |d| {
                let s = d.stats();
                s.routing_table_size + s.routing_table_size_v6
            }),
            from_trackers: n(&e.from_trackers),
            from_dht: n(&e.from_dht),
            from_lsd: n(&e.from_lsd),
            peers: n(&e.peers),
            connected: n(&e.connected),
            failed: n(&e.failed),
            trackers_answered,
            trackers_failed,
            tried: n(&e.tried),
            asked_again: n(&e.asked_again),
            tcp: over(&e.tcp),
            utp: over(&e.utp),
            proxy: over(&e.proxy),
            failures: librqbit::PeerFailure::ALL.map(|why| e.failed_for(why)),
        }
    }
}

pub struct Torrents {
    session: Arc<Session>,
    api: Api,
    /// Through a proxy: UDP trackers are dropped (`trackers::allowed`).
    proxied: bool,
    /// A test's session, on loopback ([`Config::offline`]).
    offline: bool,
    /// A test copy's peers on this computer, asked by magnet look-ups too ([`Config::lab_peers`]).
    lab_peers: Vec<SocketAddr>,
    /// librqbit's saved state (`session.json`, and each torrent's .torrent and piece map).
    session_dir: PathBuf,
    /// Each checking torrent's bytes checked and when they last moved: librqbit leaves a check
    /// it was asked to pause in Initializing, its count frozen, which isn't checking any more.
    /// Shared with the thread that reads every torrent (`watch`).
    checks: Arc<Checks>,
    /// Every torrent as last read, on a thread of its own (#693): what the window's thread
    /// asks ([`Torrents::seen`] and the rest that never wait).
    watch: watch::Watch,
    /// Torrents waiting for their check to end before they pause ([`Torrents::pause`]); a Start
    /// meanwhile takes the pause back ([`Torrents::resume`]).
    pause_after_check: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Torrents being added again with their pieces kept ([`Torrents::readd`]): they read as
    /// before until the session has them back. Shared with `watch`'s thread.
    readding: Arc<Readding>,
    /// The open files of the torrents count in this ([`Config::open_files`]).
    budget: &'static OpenFiles,
    /// Serializes lifecycle operations per info hash so background releases and user actions
    /// cannot race on `<hash>.bitv`.
    ops: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Each torrent's file priorities ([`Torrents::set_priorities`]) by info hash (lowercase):
    /// every add of it (a start, a re-add, an attach) hands them to the engine, so they hold
    /// from its first piece.
    priorities: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    /// Peers banned by hand ([`Config::banned`]), asked by the session's peer filter: changed
    /// while it runs ([`Torrents::set_banned`]).
    banned: Arc<std::sync::RwLock<HashSet<IpAddr>>>,
    /// Peers named for a torrent by hand (Add peers, [`Torrents::add_peers`]) or by its magnet
    /// link (`x.pe`, [`trackers::magnet_peers`]), by info hash (lowercase): every add of it in
    /// this session asks them first.
    named: std::sync::Mutex<std::collections::HashMap<String, Vec<SocketAddr>>>,
}

pub(crate) type Handle = Arc<librqbit::ManagedTorrent>;

/// Torrents taken out of the session and added again with their pieces kept (a file ticked,
/// Add trackers), by info hash (lowercase), and how they read before. Meanwhile librqbit has
/// nothing to say of one (out of the session), then counts the bytes it checks of a sample of
/// the pieces kept, from 0, without its files' progress: the list read 0.00 % for a moment
/// (#1648). So until it is back and checked, the window reads it as before.
type Readding = std::sync::Mutex<std::collections::HashMap<String, Before>>;

/// A torrent as it read before a re-add ([`Readding`]).
struct Before {
    stats: Stats,
    chosen: Option<Vec<usize>>,
    /// The handle taken out of the session: its metadata (the files the progress window lists)
    /// stays; its state, files and piece map went with the delete.
    handle: Handle,
    swarm: Option<Swarm>,
}

impl Before {
    /// Its numbers meanwhile: being checked (librqbit checks the pieces kept), nothing moving,
    /// as much as it had.
    fn stats(&self) -> Stats {
        Stats {
            phase: Phase::Checking,
            checked: None,
            down_speed: 0.0,
            up_speed: 0.0,
            peers_live: 0,
            seeds_live: 0,
            ..self.stats.clone()
        }
    }
}

/// What the window reads of `hash` when a reading of `h` says `now`: as before while it is
/// re-added ([`Readding`]); librqbit's own once it is back and checked, which ends the re-add.
/// It is back when `h` isn't the handle taken out. That one, listed before the delete and read
/// after, says Error: not Checking either, and it ends nothing.
fn held(readding: &Readding, h: &Handle, hash: &str, now: Stats) -> Stats {
    let mut r = readding.lock().unwrap();
    let key = hash.to_ascii_lowercase();
    match r.get(&key) {
        Some(b) if !Arc::ptr_eq(h, &b.handle) && now.phase != Phase::Checking => {
            r.remove(&key);
            now
        }
        Some(b) => b.stats(),
        None => now,
    }
}

type Checks = std::sync::Mutex<std::collections::HashMap<String, (u64, std::time::Instant)>>;

/// A paused torrent whose checked bytes haven't moved for this long has stopped checking.
const CHECK_HALTED_AFTER: Duration = Duration::from_secs(5);

/// The lowest limit a torrent can have, bytes/s: librqbit's limiter holds one second's budget
/// and asks it for a whole 16 KiB block at once; under that, every request fails and each peer
/// is dropped, so the torrent would stall instead of going slowly.
pub const MIN_RATE: u64 = 16 * 1024;

/// A rate for librqbit's limiter: 0 and None are unlimited; at least `MIN_RATE`, and above
/// u32::MAX bytes/s is clamped.
fn rate(bps: Option<u64>) -> Option<NonZeroU32> {
    bps.filter(|b| *b > 0)
        .and_then(|b| NonZeroU32::new(b.clamp(MIN_RATE, u32::MAX as u64) as u32))
}

fn id(hash: &str) -> Result<TorrentIdOrHash, TorrentError> {
    TorrentIdOrHash::parse(hash).map_err(|_| TorrentError::Unknown)
}

/// Session state captured by [`Torrents::detach`] and restored by [`Torrents::attach`].
pub struct DetachedTorrent {
    files: Option<Vec<usize>>,
    paused: bool,
    limits: Option<(Option<u64>, Option<u64>)>,
    order: PieceOrder,
    piece_map: Option<Vec<u8>>,
    /// The peers it was talking to, asked again first when it comes back (none for a plain
    /// [`Torrents::detach`]).
    peers: Vec<SocketAddr>,
}

/// The DHT's first nodes on the internet (#650): the public routers BitTorrent clients use. Any
/// one that answers is enough; they are asked together, and the rest no more once one has
/// answered. librqbit's own two alone left the DHT empty where neither answered (a name
/// resolving to an old address, a network blocking one), and magnet links without trackers
/// then found no peer. Later starts begin with the nodes saved in `dht.json`.
pub const DHT_BOOTSTRAP: &[&str] = &[
    "dht.libtorrent.org:25401",
    "dht.transmissionbt.com:6881",
    "router.bittorrent.com:6881",
    "router.utorrent.com:6881",
];

/// The DHT's first nodes: the ones a test names, else [`DHT_BOOTSTRAP`].
fn bootstrap_nodes(cfg: &Config) -> Vec<String> {
    cfg.dht_bootstrap
        .clone()
        .unwrap_or_else(|| DHT_BOOTSTRAP.iter().map(|a| (*a).to_owned()).collect())
}

/// The file in the state folder that keeps the port picked when Torrent settings name none
/// (#650): the next session listens on it again, so peers that learned it, and a router's or
/// firewall's rule for it, still reach MDM.
const PORT_FILE: &str = "listen-port";

fn saved_port(state_dir: &Path) -> Option<u16> {
    std::fs::read_to_string(state_dir.join(PORT_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|p| *p != 0)
}

/// Where the session listens, in MDM's log (#650): a listener on every address is one IPv6
/// socket that takes IPv4 too, which Windows' `netstat -p tcp` (IPv4 only) doesn't list.
/// `saved_nodes`: the DHT started from the nodes the last session saved (`dht.json`). `utp`:
/// asked to listen on uTP too (when its UDP port can't be had, librqbit's error is just before:
/// TCP only then).
fn log_network(session: &Session, saved_nodes: bool, utp: bool) {
    let on = if utp { "TCP and uTP (UDP)" } else { "TCP" };
    match session.listen_addr() {
        Some(a) if a.ip().is_unspecified() && a.is_ipv6() => tracing::info!(
            "torrents: listening for peers on {on} port {} (every address, IPv4 and IPv6: {a})",
            a.port()
        ),
        Some(a) => tracing::info!("torrents: listening for peers on {on} {a}"),
        None => tracing::info!("torrents: not listening for peers (Torrent settings or a proxy)"),
    }
    if let Some(dht) = session.get_dht() {
        tracing::info!(
            "torrents: DHT on UDP {}, starting from {}",
            dht.listen_addr(),
            if saved_nodes {
                "the nodes the last session saved, and the bootstrap nodes"
            } else {
                "the bootstrap nodes"
            }
        );
    } else {
        // Said as plainly as "on": a log silent about it can't be told from an older one.
        tracing::info!("torrents: DHT off (Torrent settings or a proxy)");
    }
}

/// How the session listens (Torrent settings, #40): None when it doesn't (switched off, or a
/// proxy: incoming connections would go around it). On `port` (0: any).
fn listener(cfg: &Config, port: u16) -> Option<ListenerOptions> {
    if !cfg.listen || cfg.proxy.is_some() {
        return None;
    }
    let v4_only = cfg.bind.as_ref().is_some_and(Bind::v4_only);
    // Offline (tests): loopback only. A set address: that one (with the port asked for). Bound
    // to an address: on it.
    let ip = cfg
        .listen_ip
        .or(match &cfg.bind {
            Some(Bind::Address(ip)) => Some(*ip),
            _ => None,
        })
        .or(cfg
            .offline
            .then_some(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)));
    Some(ListenerOptions {
        // TCP, and uTP on the same port (#1384): many peers (libtorrent's, µTorrent's) take
        // only uTP. Its UDP socket is bound as the TCP one is, to the chosen adapter (its
        // device, or its address: `bind_device_name`, `bind_ip`), and it is the one librqbit
        // dials uTP peers from, so it leaves through that adapter too.
        mode: if cfg.utp {
            ListenerMode::TcpAndUtp
        } else {
            ListenerMode::TcpOnly
        },
        listen_addr: match ip {
            Some(ip) => (ip, port).into(),
            None => {
                let mut any = ListenerOptions::default().listen_addr;
                any.set_port(port);
                any
            }
        },
        // UPnP forwards a port on the router: not through a chosen adapter (#35), and
        // pointless (and noisy) on loopback.
        enable_upnp_port_forwarding: cfg.upnp
            && !cfg.offline
            && cfg.bind.is_none()
            && ip.is_none_or(|i| !i.is_loopback()),
        ipv4_only: cfg.offline || v4_only || ip.is_some_and(|i| i.is_ipv4()),
        ..Default::default()
    })
}

/// Which UDP tracker addresses the session may send to: those on the internet
/// (`trackers::public`), as for the trackers a torrent names. None (every address) for a test's
/// session: offline (no trackers asked at all) or with its trackers on loopback.
fn udp_tracker_filter(any: bool) -> Option<librqbit::UdpTrackerAddrFilter> {
    (!any).then(|| {
        Arc::new(|tracker: SocketAddr| trackers::public(tracker.ip()))
            as librqbit::UdpTrackerAddrFilter
    })
}

/// How many ports [`port_for_both`] asks the system for before leaving the choice to librqbit.
const PORT_TRIES: usize = 20;

/// How long a session waits for the port it asks (Torrent settings', or the one saved) to be free
/// for TCP and UDP: the session before it, stopped, may still be letting its uTP socket go.
const PORT_WAIT: Duration = Duration::from_secs(2);

/// How many ports a session whose port MDM picked tries before it keeps TCP alone (#1589):
/// between the pick and librqbit's own binds (its TCP listener, then uTP's socket on the same
/// number) another program can take the port for UDP. Until the last try librqbit is told to
/// fail then (`require_utp`, MDM's rqbit fork) instead of going on without uTP, silently for the
/// session's whole run, and the session starts again on another port; the last try may keep
/// TCP alone, as before.
const UTP_TRIES: usize = 3;

/// The address the session's listeners bind on: the listener's own, with every IPv4 address for
/// an IPv4-only session on every one.
fn listener_ip(l: &ListenerOptions) -> std::net::IpAddr {
    match l.listen_addr.ip() {
        std::net::IpAddr::V6(v6) if l.ipv4_only && v6.is_unspecified() => {
            std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        }
        ip => ip,
    }
}

/// `port` on the listener `l`'s address (0: one the system gives, read back), when it is free
/// for TCP and UDP alike, tried as librqbit binds them (`librqbit::listen`: the TCP listener,
/// then librqbit-utp's socket on the same number) and let go of at once for it. A system-given
/// port is asked of the TCP side, or of UDP's with `from_udp` ([`port_for_both`] takes turns,
/// #1589): on Windows each allocator can hand out numbers in a range the system has taken from
/// the other (Hyper-V's, WSL's — `netsh int ipv4 show excludedportrange`, and those move as
/// they start and stop), and a whole run of [`PORT_TRIES`] picks from one side alone could find
/// nothing.
fn free_for_both(l: &ListenerOptions, port: u16, from_udp: bool) -> Option<u16> {
    use librqbit_dualstack_sockets::{BindOpts, UdpSocket};
    // Without the adapter's device: a port free without it is free with it.
    let ip = listener_ip(l);
    let dualstack = !l.ipv4_only;
    if port != 0 || from_udp {
        let udp = UdpSocket::bind_udp((ip, port).into(), BindOpts::default()).ok()?;
        let port = udp.bind_addr().port();
        tcp_free(ip, port, dualstack)?;
        return Some(port);
    }
    let port = tcp_free(ip, 0, dualstack)?;
    UdpSocket::bind_udp((ip, port).into(), BindOpts::default()).ok()?;
    Some(port)
}

/// The TCP port `port` (0: one the system gives) bound on `ip` as librqbit's listener binds it,
/// dual-stack on IPv6's every address unless `dualstack` is false (a plain IPv6 bind is IPv6
/// only on Windows, and a port another program has on IPv4 would probe free), and let go of at
/// once: the port, when it was free. Without the address reuse `librqbit-dualstack-sockets` sets
/// on every TCP socket, on Windows (#1589): there a bind with it takes a port another socket
/// that set it too is listening on (another of MDM's sessions), so a probe with it saw such a
/// port as free, and two sessions could pick the same one. Elsewhere the reuse only lets a bind
/// take a port whose last connections are still closing (as librqbit's own bind and Rust's
/// `TcpListener` do), never one something listens on: kept, or the port of the session just
/// stopped would probe taken for a minute.
fn tcp_free(ip: std::net::IpAddr, port: u16, dualstack: bool) -> Option<u16> {
    use socket2::{Domain, Socket, Type};
    let addr = SocketAddr::new(ip, port);
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None).ok()?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true).ok()?;
    if ip.is_ipv6() {
        socket
            .set_only_v6(!(dualstack && ip.is_unspecified()))
            .ok()?;
    }
    socket.bind(&addr.into()).ok()?;
    socket.listen(1).ok()?;
    Some(socket.local_addr().ok()?.as_socket()?.port())
}

/// A port the listener `l` can have for TCP and uTP (UDP) alike (#1384). librqbit binds TCP
/// first, on `l`'s port (0: any the system gives), then UDP on the same number; when that number
/// is taken for UDP (another program's socket: TCP and UDP ports are handed out apart; a range
/// Windows keeps for UDP only), it goes on without uTP for the whole session, saying so in its
/// log only, and the peers that take only uTP are never reached. `l`'s own port when that is free
/// for both; else (or with port 0) one the system gives for TCP, read back, that UDP has free
/// too (#1589). None when none was found.
fn port_for_both(l: &ListenerOptions) -> Option<u16> {
    let asked = l.listen_addr.port();
    if asked != 0
        && let Some(port) = free_for_both(l, asked, false)
    {
        return Some(port);
    }
    (0..PORT_TRIES).find_map(|i| free_for_both(l, 0, i % 2 == 1))
}

/// Tests only: what happens in the moment between the port's pick and librqbit's own binds
/// ([`Torrents::start`]), for the session whose state folder it is: another program taking the
/// port for UDP there, as in #1589.
#[cfg(test)]
mod gap {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    type Hook = Arc<dyn Fn(u16) + Send + Sync>;
    static HOOKS: Mutex<Vec<(PathBuf, Hook)>> = Mutex::new(Vec::new());

    /// Run `f` with the port each time the session of `state` is about to bind it.
    pub(crate) fn on(state: &Path, f: impl Fn(u16) + Send + Sync + 'static) {
        HOOKS.lock().unwrap().push((state.to_owned(), Arc::new(f)));
    }

    pub(crate) fn reached(state: &Path, port: u16) {
        let hooks: Vec<Hook> = HOOKS
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _)| s == state)
            .map(|(_, f)| f.clone())
            .collect();
        for f in hooks {
            f(port);
        }
    }
}

impl Torrents {
    pub async fn start(cfg: Config) -> Result<Torrents, TorrentError> {
        std::fs::create_dir_all(&cfg.state_dir).map_err(engine)?;
        // The single files renamed in Add torrent, for the lists read without waiting
        // (`seen_files`, `files_from_bytes`) before a torrent's storage first asks for them.
        rename_plugin::load_into_memory(&cfg.state_dir.join("session"));
        let proxied = cfg.proxy.is_some();
        // The torrents' files are opened when used, at most so many at once (#484, #525).
        let budget: &'static OpenFiles = match cfg.open_files {
            // Tests: a budget of the session's own, kept for the process's life.
            Some(max) => Box::leak(Box::new(OpenFiles::new(max))),
            None => librqbit::storage::filesystem::open_files::global(),
        };
        let v4_only = cfg.bind.as_ref().is_some_and(Bind::v4_only);
        let bind_ip = match &cfg.bind {
            Some(Bind::Address(ip)) => Some(*ip),
            _ => None,
        };
        // Offline only without one named: a test's DHT on loopback is still on.
        let dht_on = cfg.dht && !proxied && (!cfg.offline || cfg.dht_bootstrap.is_some());
        let dht = || {
            dht_on.then(|| librqbit::DhtSessionConfig {
                bootstrap_addrs: Some(bootstrap_nodes(&cfg)),
                persistence: Some(librqbit::dht::DhtPersistenceConfig {
                    dump_interval: None,
                    config_filename: Some(cfg.state_dir.join("dht.json")),
                }),
                ..Default::default()
            })
        };
        let listening = listener(&cfg, 0).is_some();
        // No port in Torrent settings: the one the last session listened on, when there was one.
        let saved = if listening && cfg.port.is_none() {
            saved_port(&cfg.state_dir)
        } else {
            None
        };
        // A list librqbit can't read would stop the session from starting: only a file there.
        let blocklist_url = with_banned(&cfg)
            .as_deref()
            .filter(|p| p.is_file())
            .and_then(|p| url::Url::from_file_path(p).ok())
            .map(|u| u.to_string());
        let banned = Arc::new(std::sync::RwLock::new(
            cfg.banned.iter().copied().collect::<HashSet<IpAddr>>(),
        ));
        let guard = tracker_http::Guard::new(cfg.proxy.as_deref(), cfg.direct);
        // `require_utp`: uTP's bind failing fails the start, so another port is tried (#1589).
        let opts = |port: u16, require_utp: bool| SessionOptions {
            dht: dht(),
            listen: listener(&cfg, port).map(|l| ListenerOptions { require_utp, ..l }),
            connect: cfg.proxy.clone().map(|proxy| ConnectionOptions {
                proxy_url: Some(proxy),
                ..Default::default()
            }),
            blocklist_url: blocklist_url.clone(),
            disable_trackers: cfg.offline,
            // Behind a proxy, UDP trackers are dropped (they would go around it): their client
            // sends from loopback, so no UDP can leave. A set listen address: that one (tests,
            // on loopback). Else librqbit's choice (every address, or loopback offline).
            udp_tracker_bind_ip: if proxied {
                Some(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST))
            } else {
                cfg.listen_ip
            },
            disable_local_service_discovery: cfg.offline
                || !cfg.lsd
                || proxied
                || cfg.bind.is_some(),
            ipv4_only: cfg.offline || v4_only,
            // Every socket of the session held to the chosen adapter (#35, #143).
            bind_device_name: match &cfg.bind {
                Some(Bind::Device { name, .. }) => Some(name.clone()),
                _ => None,
            },
            bind_ip,
            fastresume: true,
            default_storage_factory: Some(rename_plugin::storage_factory(
                cfg.state_dir.join("session"),
                cfg.require_authorization,
                budget,
            )),
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(cfg.state_dir.join("session")),
            }),
            // Major and minor only: the exact build would help someone aiming at one (#40).
            client_name_and_version: Some(format!(
                "MisterDownloadManager/{}.{}",
                env!("CARGO_PKG_VERSION_MAJOR"),
                env!("CARGO_PKG_VERSION_MINOR")
            )),
            // Its HTTP clients (trackers, UPnP) with MDM's TLS setup: on a system without CA
            // certificates librqbit's own can't be built and the session wouldn't start; with
            // it, plain HTTP trackers work and HTTPS ones fail saying why (mdm_engine::tls).
            // A tracker's redirects and the addresses its name leads to are held to the same
            // rule as the trackers a torrent names (`tracker_http`).
            configure_http_client: Some({
                let guard = guard.clone();
                Arc::new(move |b| guard.configure(b))
            }),
            // UPnP's own: the router is on the local network, which the trackers' client keeps
            // away from. librqbit asks only the device that answered its search, at its own
            // address; this client looks up no name and follows no redirect off it.
            configure_upnp_http_client: Some(Arc::new(tracker_http::configure_upnp)),
            // A UDP tracker's addresses, as its name resolves, held to the rule of the trackers
            // a torrent names: a name that leads to this computer or the local network isn't
            // sent anything (HTTP trackers: `tracker_http`).
            udp_tracker_filter: udp_tracker_filter(cfg.offline || cfg.local_udp_trackers),
            // The peers others name (trackers, the DHT, other peers), only at addresses on the
            // internet: one on this computer or the local network would let a torrent make MDM
            // connect into the network it sits in, as a tracker there would (`trackers`). The
            // local network's peers come from local peer discovery, which isn't asked. A test's
            // session has its peers on loopback.
            // Never a peer banned by hand (`banned`, changed while the session runs), offline too.
            peer_filter: Some({
                let (banned, offline) = (banned.clone(), cfg.offline);
                Arc::new(move |peer: SocketAddr| {
                    !banned.read().unwrap().contains(&peer.ip())
                        && (offline || trackers::public(peer.ip()))
                }) as librqbit::PeerFilter
            }),
            // librqbit notices the network coming back (a new address, a wake from sleep, the
            // DHT answering again) and dials the peers that died with it at once. A test's
            // session is on loopback and is told itself (`Session::network_changed`): the
            // computer running the tests changing networks doesn't reach it.
            disable_network_watch: cfg.offline,
            encryption: cfg.encryption,
            // Web seeds (#2155): fetched with the client above (MDM's TLS, its proxy, the
            // trackers' rule for names and redirects) within the session's limits; only those
            // on the internet (`web_seed_allowed`).
            web_seed_filter: Some({
                let local = cfg.local_web_seeds || cfg.offline;
                Arc::new(move |u: &url::Url| web_seed_allowed(u, proxied, local))
                    as librqbit::WebSeedFilter
            }),
            ..Default::default()
        };
        prepare_saved(&cfg.state_dir.join("session"), proxied);
        let saved_nodes = dht_on && cfg.state_dir.join("dht.json").is_file();
        let output = cfg.state_dir.join("unsorted");
        // With uTP, a port that UDP has free too (`port_for_both`), else librqbit's choice.
        let with_utp = |port: u16| listener(&cfg, port).filter(|_| cfg.utp);
        let for_both = |port: u16| with_utp(port).and_then(|l| port_for_both(&l));
        // The port asked, once free for both (or after `PORT_WAIT`).
        let asked_free = match cfg.port.or(saved).and_then(|p| with_utp(p).map(|l| (p, l))) {
            Some((port, l)) => {
                let deadline = std::time::Instant::now() + PORT_WAIT;
                loop {
                    let free = free_for_both(&l, port, false).is_some();
                    if free || std::time::Instant::now() >= deadline {
                        break free;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            None => true,
        };
        let port = match (cfg.port, saved) {
            // A port set in Torrent settings is kept: TCP only while UDP can't have it.
            (Some(port), _) => {
                if !asked_free {
                    tracing::warn!(
                        "torrents: port {port} is taken for UDP; uTP is off until it is free"
                    );
                }
                port
            }
            (None, Some(saved)) if asked_free => saved,
            // The saved port taken for UDP (or TCP): another that both have free.
            (None, Some(saved)) => match for_both(0) {
                Some(port) => {
                    tracing::warn!(
                        "torrents: port {saved} is no longer free for TCP and UDP; taking {port}"
                    );
                    port
                }
                None => saved,
            },
            (None, None) => for_both(0).unwrap_or(0),
        };
        // The session, with its uTP made sure of (#1589): a port free for both when it was
        // picked can be taken for UDP in the moment before librqbit binds it (another program,
        // or a parallel session's own pick in a test run full of them), and librqbit would then
        // keep TCP alone, without uTP, silently for the session's whole run. (It can't be held
        // until then: librqbit binds its own UDP.) So a port MDM picked is asked with uTP
        // required, and a start that fails on it (uTP's bind, or the port taken for TCP since)
        // tries another, UTP_TRIES ports in all; the last keeps TCP alone if it must, as before.
        // A port set in Torrent settings is kept as asked for (warned above): TCP alone while
        // UDP can't have it, never moved away from.
        let picked = cfg.port.is_none();
        let mut port = port;
        let mut try_ = 1;
        let session = loop {
            let last = !picked || try_ == UTP_TRIES;
            #[cfg(test)]
            gap::reached(&cfg.state_dir, port);
            match Session::new_with_opts(output.clone(), opts(port, !last)).await {
                Ok(started) => break started,
                Err(e) if !last => {
                    tracing::warn!(
                        "torrents: can't listen on port {port} for TCP and uTP ({e:#}); taking another one"
                    );
                    port = for_both(0).unwrap_or(0);
                    try_ += 1;
                    if try_ == UTP_TRIES {
                        tracing::warn!(
                            "torrents: last port tried; the session keeps TCP alone if uTP can't have it"
                        );
                    }
                }
                // With its causes: "error starting listeners: error binding: …" says why (an
                // adapter's address gone, #143).
                Err(e) => return Err(engine(format!("{e:#}"))),
            }
        };
        log_network(&session, saved_nodes, listening && cfg.utp);
        if let (true, None, Some(addr)) = (listening, cfg.port, session.listen_addr())
            && saved != Some(addr.port())
        {
            let _ = std::fs::write(cfg.state_dir.join(PORT_FILE), addr.port().to_string());
        }
        let api = Api::new(session.clone(), None);
        let checks: Arc<Checks> = Default::default();
        let readding: Arc<Readding> = Default::default();
        // The first reading here, so the torrents restored are known from the start.
        let first = read_all(&session, &api, &checks, &readding, &HashSet::new());
        let watch = {
            let (session, api, checks, readding) = (
                session.clone(),
                api.clone(),
                checks.clone(),
                readding.clone(),
            );
            watch::Watch::start(first, watch::EVERY, move |wanted| {
                read_all(&session, &api, &checks, &readding, wanted)
            })
        };
        Ok(Torrents {
            session,
            api,
            proxied,
            offline: cfg.offline,
            lab_peers: cfg.lab_peers.clone(),
            session_dir: cfg.state_dir.join("session"),
            checks,
            watch,
            pause_after_check: Default::default(),
            readding,
            budget,
            ops: Default::default(),
            priorities: Default::default(),
            banned,
            named: Default::default(),
        })
    }

    fn op_lock(&self, hash: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.ops
            .lock()
            .unwrap()
            .entry(hash.to_ascii_lowercase())
            .or_default()
            .clone()
    }

    /// How many of the torrents' files are open now (its budget's count).
    pub fn open_files(&self) -> usize {
        self.budget.open_count()
    }

    /// The file list, without downloading. A magnet asks the swarm, for at most `wait`; how
    /// that goes counts in `lookup`, if given, and is written in the log (`lookup_log`).
    pub async fn metadata(
        &self,
        src: &Source,
        wait: Duration,
        lookup: Option<&Lookup>,
    ) -> Result<Meta, TorrentError> {
        // Every magnet's lookup is counted, for the log, also when nobody shows the wait.
        let uncounted = Lookup::default();
        let lookup = lookup.or(matches!(src, Source::Magnet(_)).then_some(&uncounted));
        // The peers a magnet names (`x.pe`, #2738), held to the rule of the peers others name.
        let mut named: Vec<SocketAddr> = match src {
            Source::Magnet(m) => trackers::magnet_peers(m, |a| self.may_ask(a)),
            Source::File(_) => Vec::new(),
        };
        // A test copy's local swarm (`Config::lab_peers`, empty outside tests).
        named.extend(self.lab_peers.iter().copied());
        let add = match src {
            // Only the trackers MDM may contact (#40, `trackers`).
            Source::Magnet(m) => {
                let m = trackers::filter_magnet(m, self.proxied);
                if let Some(l) = lookup {
                    l.trackers
                        .store(trackers::in_magnet(&m).len(), Ordering::Relaxed);
                }
                AddTorrent::from_url(m)
            }
            Source::File(b) => {
                // Read here before librqbit reads it (`check_pieces`).
                check_bytes(b)?;
                AddTorrent::from_bytes(
                    trackers::filter_torrent(b, self.proxied).ok_or(TorrentError::NotATorrent)?,
                )
            }
        };
        if let Some(l) = lookup {
            let dht = self.session.get_dht();
            l.dht_on.store(dht.is_some(), Ordering::Relaxed);
            if let Some(d) = dht {
                let _ = l.dht.set(d.clone());
            }
        }
        // After what may fail before anyone is asked: a lookup that starts has an end to tell.
        let log = lookup
            .filter(|_| matches!(src, Source::Magnet(_)))
            .map(lookup_log::LookupLog::start);
        let opts = AddTorrentOptions {
            list_only: true,
            metadata_progress: lookup.map(|l| l.engine.clone()),
            initial_peers: (!named.is_empty()).then(|| named.clone()),
            ..Default::default()
        };
        let asked = self
            .ask_swarm(add, opts, wait, log, lookup_log::EVERY)
            .await;
        let res = asked.ok_or(TorrentError::MetadataTimeout)?.map_err(|e| {
            let text = format!("{e:#}");
            if text.contains("decoding torrent") || text.contains("valid magnet") {
                TorrentError::NotATorrent
            } else {
                engine(text)
            }
        })?;
        let AddTorrentResponse::ListOnly(r) = res else {
            return Err(engine("the torrent was started instead of listed"));
        };
        // Refused before anyone picks files from it (#40).
        safe_names(r.info.iter_file_details())?;
        // Its start (and every add in this session) asks them too.
        self.name_peers(&r.info_hash.as_string(), &named);
        let mut peers = named;
        for p in r.seen_peers {
            if !peers.contains(&p) {
                peers.push(p);
            }
        }
        let files = r
            .info
            .iter_file_details()
            .map(|f| FileEntry {
                path: f.filename.to_pathbuf(),
                size: f.len,
                padding: f.attrs().padding,
            })
            .collect();
        Ok(Meta {
            name: r
                .info
                .name()
                .map(|n| n.into_owned())
                .unwrap_or_else(|| r.info_hash.as_string()),
            info_hash: r.info_hash.as_string(),
            files,
            piece_length: r.info.lengths().default_piece_length(),
            torrent: r.torrent_bytes.to_vec(),
            peers,
        })
    }

    /// librqbit's look at a torrent, for at most `wait` (None: it took longer); a magnet's
    /// writes how it goes in `log`, a line `every` so often and one at its end.
    async fn ask_swarm(
        &self,
        add: AddTorrent<'_>,
        opts: AddTorrentOptions,
        wait: Duration,
        log: Option<lookup_log::LookupLog<'_>>,
        every: Duration,
    ) -> Option<anyhow::Result<AddTorrentResponse>> {
        let asked = tokio::time::timeout(wait, self.session.add_torrent(add, Some(opts)));
        let Some(log) = log else {
            return asked.await.ok();
        };
        let asked = log.watch(asked, every).await.ok();
        log.end(match &asked {
            Some(Ok(_)) => lookup_log::End::Found,
            Some(Err(_)) => lookup_log::End::Failed,
            None => lookup_log::End::TimedOut,
        });
        asked
    }

    /// Start (or keep) a torrent: `files` are indexes into `Meta::files` (None: all), each saved
    /// at `folder` + its path (see `Meta::folder_in`).
    pub async fn add(
        &self,
        torrent: &[u8],
        folder: &Path,
        files: Option<Vec<usize>>,
        peers: Vec<SocketAddr>,
        paused: bool,
    ) -> Result<String, TorrentError> {
        // Checked here too, whatever the caller (the app, the command line, a saved torrent).
        let wanted = torrent_hash(torrent)?;
        let lock = self.op_lock(&wanted);
        let _guard = lock.lock().await;
        self.add_unlocked(torrent, folder, files, peers, paused)
            .await
    }

    async fn add_unlocked(
        &self,
        torrent: &[u8],
        folder: &Path,
        files: Option<Vec<usize>>,
        peers: Vec<SocketAddr>,
        paused: bool,
    ) -> Result<String, TorrentError> {
        let wanted = torrent_hash(torrent)?;
        // One whose trackers can't be read to be checked isn't started.
        let torrent =
            trackers::filter_torrent(torrent, self.proxied).ok_or(TorrentError::NotATorrent)?;
        let peers = self.first_peers(&wanted, peers);
        let opts = AddTorrentOptions {
            paused,
            only_files: files,
            file_priorities: self.priorities_of(&wanted),
            output_folder: Some(folder.to_string_lossy().into_owned()),
            // Resuming after a restart finds our own partial files there.
            overwrite: true,
            initial_peers: (!peers.is_empty()).then_some(peers),
            ..Default::default()
        };
        // Adds run side by side: librqbit gives each torrent an id of its own (rqbit #711; two
        // adds at once took the same id, and the second got the first's handle, #39).
        let res = self
            .session
            .add_torrent(AddTorrent::from_bytes(torrent), Some(opts))
            .await
            .map_err(engine)?;
        let handle = res
            .into_handle()
            .ok_or_else(|| engine("the torrent was listed instead of started"))?;
        let got = handle.info_hash().as_string();
        if got != wanted {
            return Err(engine(format!(
                "the session answered with another torrent ({got}) for {wanted}"
            )));
        }
        self.refresh(&got);
        Ok(got)
    }

    /// Whether the session still has it (resume data from an earlier run).
    pub fn has(&self, hash: &str) -> bool {
        id(hash).is_ok_and(|i| self.session.get(i).is_some())
    }

    /// Its numbers now, from librqbit: this waits while the torrent's state is held (a pause
    /// waits for the writes under way, #693), so never on the window's thread, which takes
    /// [`Self::seen`].
    pub fn stats(&self, hash: &str) -> Result<Stats, TorrentError> {
        let h = self.session.get(id(hash)?).ok_or(TorrentError::Unknown)?;
        Ok(stats_of(&h, hash, &self.checks))
    }

    /// Read it again now, after a change made here: what the window takes ([`Self::seen`])
    /// says so at once, not at the next reading. Waits as [`Self::stats`] does.
    fn refresh(&self, hash: &str) {
        let seen = id(hash)
            .ok()
            .and_then(|i| self.session.get(i))
            .map(|h| read_one(&h, hash, &self.checks, &self.readding));
        self.watch.put(hash, seen);
    }

    /// Its numbers as last read (None: not in the session). They are read every 200 ms on a
    /// thread of their own, and at once after each change made here (#693). Never waits on
    /// librqbit: the window's thread asks this.
    pub fn seen(&self, hash: &str) -> Option<Stats> {
        self.watch.get(hash).map(|s| s.stats.clone())
    }

    /// Its files (as in `Meta::files`), which are chosen (None: all), and the piece size, as
    /// last read. Never waits, as [`Self::seen`].
    pub fn seen_files(&self, hash: &str) -> Option<(Vec<FileEntry>, Option<Vec<usize>>, u32)> {
        let seen = self.watch.get(hash)?;
        let (mut files, piece) = files_of(seen.handle.as_ref()?)?;
        // A single file renamed in Add torrent, from memory: no disk read here.
        rename_plugin::apply_from_memory(hash, &mut files);
        Some((files, seen.chosen.clone(), piece))
    }

    /// Its peers, trackers and pieces as last read; asking keeps them read for 2 s more (the
    /// first time, they come with the next reading: empty until then). Never waits, as
    /// [`Self::seen`].
    pub fn seen_swarm(&self, hash: &str) -> Swarm {
        self.watch.want(hash);
        self.watch
            .get(hash)
            .and_then(|s| s.swarm.clone())
            .unwrap_or_default()
    }

    /// Its librqbit handle as last read: for what doesn't wait on its state (its limits, its
    /// piece order, its metadata). librqbit's own list waits while an add opens the files.
    fn handle(&self, hash: &str) -> Option<Handle> {
        self.watch.get(hash)?.handle.clone()
    }

    /// The peers it is talking to.
    pub fn peers(&self, hash: &str) -> Vec<Peer> {
        match id(hash) {
            Ok(i) => peers_of(&self.api, i),
            Err(_) => Vec::new(),
        }
    }

    /// Its files (as in `Meta::files`), which are chosen (None: all), and the piece size.
    pub fn files(&self, hash: &str) -> Option<(Vec<FileEntry>, Option<Vec<usize>>, u32)> {
        let h = self.session.get(id(hash).ok()?)?;
        let (mut files, piece) = files_of(&h)?;
        rename_plugin::apply_to_entries(&self.session_dir, hash, &mut files);
        Some((files, h.only_files(), piece))
    }

    pub fn trackers(&self, hash: &str) -> Vec<String> {
        match id(hash).ok().and_then(|i| self.session.get(i)) {
            Some(h) => trackers_of(&h),
            None => Vec::new(),
        }
    }

    /// Which pieces are there (empty while it isn't checked yet).
    pub fn pieces(&self, hash: &str) -> Vec<bool> {
        match id(hash) {
            Ok(i) => pieces_of(&self.api, i),
            Err(_) => Vec::new(),
        }
    }

    pub async fn pause(&self, hash: &str) -> Result<(), TorrentError> {
        let res = self.pause_now(hash).await;
        self.refresh(hash);
        res
    }

    async fn pause_now(&self, hash: &str) -> Result<(), TorrentError> {
        let h = self.session.get(id(hash)?).ok_or(TorrentError::Unknown)?;
        match h.stats().state {
            TorrentStatsState::Paused => Ok(()),
            // librqbit pausing a check stops it where it is and leaves the torrent Initializing
            // for good (a Recheck stuck at 17 %): the check ends first, then it is paused.
            // Still so with rqbit #721, which keeps only a pause that comes after the check's
            // last piece: without this, `pausing_during_the_check_lets_it_finish` stops at 0 %.
            TorrentStatsState::Initializing { .. } => {
                let session = self.session.clone();
                let (wanted, hash) = (self.pause_after_check.clone(), hash.to_owned());
                wanted.lock().unwrap().insert(hash.clone());
                tokio::spawn(async move {
                    let checked = h.wait_until_initialized().await.is_ok();
                    let still_wanted = wanted.lock().unwrap().remove(&hash);
                    if checked
                        && still_wanted
                        && !matches!(h.stats().state, TorrentStatsState::Paused)
                    {
                        let _ = session.pause(&h).await;
                    }
                });
                Ok(())
            }
            _ => self.session.pause(&h).await.map_err(engine),
        }
    }

    /// Start it again. One still checking its files (added paused, or restored at start) is
    /// waited for: it is Paused only once checked, and unpausing it before did nothing, so it
    /// stayed paused (seen on Linux, where the check took longer than the call).
    pub async fn resume(&self, hash: &str) -> Result<(), TorrentError> {
        let res = self.resume_now(hash).await;
        self.refresh(hash);
        res
    }

    async fn resume_now(&self, hash: &str) -> Result<(), TorrentError> {
        let h = self.session.get(id(hash)?).ok_or(TorrentError::Unknown)?;
        // A pause waiting for the check to end is taken back: the last click wins.
        self.pause_after_check.lock().unwrap().remove(hash);
        let st = h.stats();
        // A check librqbit stopped (paused while checking) never ends by itself: starting the
        // torrent starts the check again. One still checking is waited for, as above.
        let halted = matches!(st.state, TorrentStatsState::Initializing { paused: true })
            && check_halted(&self.checks, hash, st.progress_bytes);
        if matches!(st.state, TorrentStatsState::Initializing { .. }) && !halted {
            h.wait_until_initialized().await.map_err(engine)?;
        }
        if !halted && !matches!(h.stats().state, TorrentStatsState::Paused) {
            return Ok(());
        }
        self.session.unpause(&h).await.map_err(engine)
    }

    /// The order its pieces are downloaded in (#39). Never waits, as [`Self::seen`].
    pub fn order(&self, hash: &str) -> Option<PieceOrder> {
        Some(self.handle(hash)?.piece_order())
    }

    /// Change the order its pieces are downloaded in, running or not: the next piece each peer
    /// is asked for follows it (#39). Never waits, as [`Self::seen`].
    pub fn set_order(&self, hash: &str, order: PieceOrder) -> Result<(), TorrentError> {
        let h = self.handle(hash).ok_or(TorrentError::Unknown)?;
        h.set_piece_order(order);
        Ok(())
    }

    /// Each file's priority level ([`FilePriority::level`] by its index in the torrent; a file
    /// past the end is Normal), kept for every later add of it and applied now if the session
    /// has it: the next piece each peer is asked for follows them. Which files are downloaded
    /// at all is [`Self::choose`]'s. Never waits, as [`Self::seen`].
    pub fn set_priorities(&self, hash: &str, levels: Vec<u8>) {
        let mut levels = levels;
        while levels.last() == Some(&0) {
            levels.pop();
        }
        if let Some(h) = self.handle(hash) {
            h.set_file_priorities(levels.clone());
        }
        let mut all = self.priorities.lock().unwrap();
        if levels.is_empty() {
            all.remove(&hash.to_ascii_lowercase());
        } else {
            all.insert(hash.to_ascii_lowercase(), levels);
        }
    }

    /// Each file's priority level as the engine has them (empty: all Normal).
    pub fn priorities(&self, hash: &str) -> Vec<u8> {
        match self.handle(hash) {
            Some(h) => h.file_priorities(),
            None => self.priorities_of(hash).unwrap_or_default(),
        }
    }

    fn priorities_of(&self, hash: &str) -> Option<Vec<u8>> {
        self.priorities
            .lock()
            .unwrap()
            .get(&hash.to_ascii_lowercase())
            .cloned()
    }

    /// Change which files are downloaded.
    pub async fn choose(&self, hash: &str, files: &HashSet<usize>) -> Result<(), TorrentError> {
        let h = self.session.get(id(hash)?).ok_or(TorrentError::Unknown)?;
        let res = self
            .session
            .update_only_files(&h, files)
            .await
            .map_err(engine);
        self.refresh(hash);
        res
    }

    /// Take it out of the session and add it again from `torrent` (its .torrent, perhaps with
    /// trackers added): the same folder, chosen files, paused or not, own limits and piece
    /// order. With
    /// `recheck`, every piece is read and checked again (Recheck); without, the pieces it had
    /// are kept (librqbit's saved piece map, which it checks on a sample) and only the .torrent
    /// changes (Add trackers).
    pub async fn readd(
        &self,
        hash: &str,
        torrent: &[u8],
        recheck: bool,
    ) -> Result<(), TorrentError> {
        let lock = self.op_lock(hash);
        let _guard = lock.lock().await;
        let res = self.readd_now(hash, torrent, recheck).await;
        if res.is_err() {
            // Not back (or never out): it reads as librqbit says.
            self.readding
                .lock()
                .unwrap()
                .remove(&hash.to_ascii_lowercase());
        }
        self.refresh(hash);
        res
    }

    async fn readd_now(
        &self,
        hash: &str,
        torrent: &[u8],
        recheck: bool,
    ) -> Result<(), TorrentError> {
        check_bytes(torrent)?;
        let h = self.session.get(id(hash)?).ok_or(TorrentError::Unknown)?;
        let folder = PathBuf::from(
            self.api
                .api_torrent_details(id(hash)?)
                .map_err(engine)?
                .output_folder,
        );
        let (files, paused) = (h.only_files(), h.is_paused());
        let limits = self.torrent_limits(hash);
        let order = h.piece_order();
        // The peers it is talking to are asked again at once: a file ticked while it downloads
        // re-adds it, and its download goes on without waiting for trackers or the DHT.
        let peers: Vec<SocketAddr> = peers_of(&self.api, id(hash)?)
            .iter()
            .filter_map(|p| p.addr.parse().ok())
            .collect();
        let map = self.piece_map_path(hash);
        let kept = if recheck {
            None
        } else {
            self.piece_map_now(hash, &h).await
        };
        // Its pieces kept, it reads as now (paused, every piece it has) until it is back; a
        // Recheck counts its check from 0, which is what it shows.
        if !recheck {
            let before = Before {
                stats: stats_of(&h, hash, &self.checks),
                chosen: files.clone(),
                handle: h.clone(),
                swarm: self.watch.get(hash).and_then(|s| s.swarm.clone()),
            };
            self.readding
                .lock()
                .unwrap()
                .insert(hash.to_ascii_lowercase(), before);
        }
        drop(h);
        self.session
            .delete(id(hash)?, false)
            .await
            .map_err(engine)?;
        // librqbit removes the piece map with the torrent; on Windows a file still mapped is
        // removed only once unmapped, so it is waited for: a recheck that found it would check
        // only a sample.
        if recheck {
            remove_piece_map(&map).await;
        } else if let Some(bits) = kept {
            put_piece_map(&map, &bits).await;
        }
        // The op lock for this torrent is held (`readd`): added without taking it again.
        self.add_unlocked(torrent, &folder, files, peers, paused)
            .await?;
        if let Some((down, up)) = limits {
            let _ = self.set_torrent_limits(hash, down, up);
        }
        let _ = self.set_order(hash, order);
        Ok(())
    }

    /// Ask its trackers (and the DHT) for peers again now: a running torrent is paused and
    /// started again, which announces it afresh; a paused one announces when it starts.
    pub async fn reannounce(&self, hash: &str) -> Result<(), TorrentError> {
        let h = self.session.get(id(hash)?).ok_or(TorrentError::Unknown)?;
        if !matches!(h.stats().state, TorrentStatsState::Live) {
            return Ok(());
        }
        let res = match self.session.pause(&h).await {
            Ok(()) => self.session.unpause(&h).await,
            Err(e) => Err(e),
        };
        self.refresh(hash);
        res.map_err(engine)
    }

    /// Take it out of the session; the files stay unless `delete_files`.
    pub async fn remove(&self, hash: &str, delete_files: bool) -> Result<(), TorrentError> {
        let lock = self.op_lock(hash);
        let _guard = lock.lock().await;
        self.readding
            .lock()
            .unwrap()
            .remove(&hash.to_ascii_lowercase());
        self.priorities
            .lock()
            .unwrap()
            .remove(&hash.to_ascii_lowercase());
        let res = self
            .session
            .delete(id(hash)?, delete_files)
            .await
            .map_err(engine);
        self.refresh(hash);
        res
    }

    /// Take a finished torrent out of the session while keeping its piece map (`.bitv`), so
    /// ticking another file later fastresumes verified pieces instead of hashing everything again.
    pub async fn release(&self, hash: &str) -> Result<(), TorrentError> {
        let lock = self.op_lock(hash);
        let _guard = lock.lock().await;
        let tid = id(hash)?;
        let h = self.session.get(tid).ok_or(TorrentError::Unknown)?;
        let kept = self.piece_map_now(hash, &h).await;
        drop(h);
        self.readding
            .lock()
            .unwrap()
            .remove(&hash.to_ascii_lowercase());
        self.session.delete(tid, false).await.map_err(engine)?;
        if let Some(bits) = kept {
            put_piece_map(&self.piece_map_path(hash), &bits).await;
        }
        self.refresh(hash);
        Ok(())
    }

    /// Delete any saved piece map (`.bitv`) for `hash` so the next add runs a full piece check.
    pub async fn clear_piece_map(&self, hash: &str) {
        let lock = self.op_lock(hash);
        let _guard = lock.lock().await;
        remove_piece_map(&self.piece_map_path(hash)).await;
    }

    /// Detach a torrent from the session before renaming its folder on disk, preserving its
    /// saved piece bitmap, chosen files, pause state, rate limits and piece order so [`Self::attach`]
    /// can restore sharing at the new folder (or back at the old folder if the rename fails).
    pub async fn detach(&self, hash: &str) -> Result<Option<DetachedTorrent>, TorrentError> {
        self.detach_as(hash, false).await
    }

    /// [`Self::detach`] for a torrent that comes back at once ([`Self::attach`]): meanwhile it
    /// reads as it was (paused, its pieces), as a re-add does, so the download it is in the list
    /// waits instead of failing; and the peers it was talking to are asked again first. Renaming
    /// a file inside it on disk (#2738) needs its files closed.
    pub async fn detach_for_a_moment(
        &self,
        hash: &str,
    ) -> Result<Option<DetachedTorrent>, TorrentError> {
        self.detach_as(hash, true).await
    }

    async fn detach_as(
        &self,
        hash: &str,
        bridge: bool,
    ) -> Result<Option<DetachedTorrent>, TorrentError> {
        let lock = self.op_lock(hash);
        let _guard = lock.lock().await;
        let tid = id(hash)?;
        let Some(h) = self.session.get(tid) else {
            return Ok(None);
        };
        let (files, paused) = (h.only_files(), h.is_paused());
        let limits = self.torrent_limits(hash);
        let order = h.piece_order();
        let peers: Vec<SocketAddr> = if bridge {
            peers_of(&self.api, tid)
                .iter()
                .filter_map(|p| p.addr.parse().ok())
                .collect()
        } else {
            Vec::new()
        };
        if bridge {
            let before = Before {
                stats: stats_of(&h, hash, &self.checks),
                chosen: files.clone(),
                handle: h.clone(),
                swarm: self.watch.get(hash).and_then(|s| s.swarm.clone()),
            };
            self.readding
                .lock()
                .unwrap()
                .insert(hash.to_ascii_lowercase(), before);
        }
        let piece_map = self.piece_map_now(hash, &h).await;
        drop(h);
        if let Err(e) = self.session.delete(tid, false).await {
            self.readding
                .lock()
                .unwrap()
                .remove(&hash.to_ascii_lowercase());
            return Err(engine(e));
        }
        Ok(Some(DetachedTorrent {
            files,
            paused,
            limits,
            order,
            piece_map,
            peers,
        }))
    }

    /// A torrent taken out by [`Self::detach_for_a_moment`] that isn't coming back: it no longer
    /// reads as it was.
    pub fn forget_moment(&self, hash: &str) {
        self.readding
            .lock()
            .unwrap()
            .remove(&hash.to_ascii_lowercase());
        self.refresh(hash);
    }

    /// Re-attach a torrent detached by [`Self::detach`] at `folder`, restoring its saved piece
    /// bitmap, chosen files, pause state, rate limits and piece order.
    pub async fn attach(
        &self,
        hash: &str,
        torrent: &[u8],
        folder: &Path,
        fallback_files: Option<Vec<usize>>,
        detached: Option<DetachedTorrent>,
    ) -> Result<(), TorrentError> {
        let lock = self.op_lock(hash);
        let _guard = lock.lock().await;
        let (files, paused, limits, order, piece_map, peers) = match detached {
            Some(d) => (
                d.files,
                d.paused,
                d.limits,
                Some(d.order),
                d.piece_map,
                d.peers,
            ),
            None => (fallback_files, false, None, None, None, Vec::new()),
        };
        if let Some(bits) = piece_map {
            put_piece_map(&self.piece_map_path(hash), &bits).await;
        }
        if let Err(e) = self
            .add_unlocked(torrent, folder, files, peers, paused)
            .await
        {
            // Not back: it reads as librqbit says (absent), not as it was.
            self.readding
                .lock()
                .unwrap()
                .remove(&hash.to_ascii_lowercase());
            self.refresh(hash);
            return Err(e);
        }
        self.refresh(hash);
        if let Some((down, up)) = limits {
            let _ = self.set_torrent_limits(hash, down, up);
        }
        if let Some(order) = order {
            let _ = self.set_order(hash, order);
        }
        Ok(())
    }

    /// librqbit's saved piece map of a torrent, `<session>/<hash>.bitv`.
    fn piece_map_path(&self, hash: &str) -> PathBuf {
        self.session_dir
            .join(format!("{}.bitv", hash.to_ascii_lowercase()))
    }

    /// Its piece map with every piece it has now, as the `.bitv` file librqbit reads back (one
    /// bit a piece, the first piece the high bit of the first byte), before it is taken out of
    /// the session. librqbit keeps the map in memory and writes it to disk only every 16 MiB of
    /// pieces (and once more when it is dropped, after the file is gone), so the file alone
    /// lacks the pieces since: they would be fetched again. A running torrent is paused first,
    /// so no piece comes between this map and its removal. Without a map in memory (still
    /// being checked), the file as it is.
    async fn piece_map_now(&self, hash: &str, h: &Handle) -> Option<Vec<u8>> {
        if matches!(h.stats().state, TorrentStatsState::Live) {
            let _ = self.session.pause(h).await;
        }
        match self.api.api_dump_haves(id(hash).ok()?) {
            Ok((bits, _)) => Some(bits.as_raw_slice().to_vec()),
            Err(_) => std::fs::read(self.piece_map_path(hash)).ok(),
        }
    }

    /// Every torrent the session holds (to forget ones the app no longer lists).
    pub fn hashes(&self) -> Vec<String> {
        self.session
            .with_torrents(|all| all.map(|(_, h)| h.info_hash().as_string()).collect())
    }

    /// The whole session's download limit, bytes/s (None: unlimited): every torrent together.
    /// Setting the same rate again changes nothing (a new limiter would start a new burst), so
    /// it may be called often.
    pub fn set_download_limit(&self, bps: Option<u64>) {
        let want = rate(bps);
        if self.session.ratelimits.get_config().download_bps != want {
            self.session.ratelimits.set_download_bps(want);
        }
    }

    /// The whole session's download limit now, bytes/s (None: unlimited).
    pub fn download_limit(&self) -> Option<u64> {
        let c = self.session.ratelimits.get_config();
        c.download_bps.map(|b| u64::from(b.get()))
    }

    /// The whole session's upload limit, bytes/s (None: unlimited): every torrent together.
    /// The same rate again changes nothing, as for [`Self::set_download_limit`].
    pub fn set_upload_limit(&self, bps: Option<u64>) {
        let want = rate(bps);
        if self.session.ratelimits.get_config().upload_bps != want {
            self.session.ratelimits.set_upload_bps(want);
        }
    }

    /// The whole session's upload limit now, bytes/s (None: unlimited).
    pub fn upload_limit(&self) -> Option<u64> {
        let c = self.session.ratelimits.get_config();
        c.upload_bps.map(|b| u64::from(b.get()))
    }

    /// One torrent's own limits, bytes/s (None: unlimited), on top of the session's. They apply
    /// at once, running or paused, and last while the session runs (librqbit doesn't save them).
    /// Never waits, as [`Self::seen`].
    pub fn set_torrent_limits(
        &self,
        hash: &str,
        down: Option<u64>,
        up: Option<u64>,
    ) -> Result<(), TorrentError> {
        let h = self.handle(hash).ok_or(TorrentError::Unknown)?;
        let want = librqbit::limits::LimitsConfig {
            download_bps: rate(down),
            upload_bps: rate(up),
        };
        // The same limits again change nothing (a new limiter would start a new burst), so
        // they may be set often.
        if h.ratelimits() != want {
            h.set_ratelimits(want);
        }
        Ok(())
    }

    /// One torrent's own limits (down, up), as `set_torrent_limits` stored them. Never waits.
    pub fn torrent_limits(&self, hash: &str) -> Option<(Option<u64>, Option<u64>)> {
        let h = self.handle(hash)?;
        let c = h.ratelimits();
        let get = |v: Option<NonZeroU32>| v.map(|b| u64::from(b.get()));
        Some((get(c.download_bps), get(c.upload_bps)))
    }

    /// Where peers can reach us (None when not listening).
    /// The peers banned by hand from now on ([`Config::banned`]): the session's peer filter
    /// asks this, so no tracker, DHT node or peer leads to them again. A peer it is talking to
    /// now stays until its torrent is added again ([`Torrents::readd`]: the app does, Ban).
    pub fn set_banned(&self, ips: &[IpAddr]) {
        let wanted: HashSet<IpAddr> = ips.iter().copied().collect();
        let mut now = self.banned.write().unwrap();
        if *now != wanted {
            *now = wanted;
        }
    }

    /// Whether a peer someone else named (a magnet link) may be asked: the session's peer filter
    /// (not banned; on the internet, unless the session is a test's on loopback).
    fn may_ask(&self, peer: SocketAddr) -> bool {
        !self.is_banned(peer.ip()) && (self.offline || trackers::public(peer.ip()))
    }

    /// Protocol encryption for the peer connections made and accepted from now on (#2654);
    /// those already open stay as they are.
    pub fn set_encryption(&self, policy: Encryption) {
        if self.session.encryption() != policy {
            self.session.set_encryption(policy);
        }
    }

    /// Whether `ip` is banned by hand ([`Torrents::set_banned`]).
    pub fn is_banned(&self, ip: IpAddr) -> bool {
        self.banned.read().unwrap().contains(&ip)
    }

    /// Ask `peers` for this torrent too, at once (Add peers, #2738): it is added again with its
    /// pieces kept ([`Torrents::readd`]) and talks to them first, and to them again at every add
    /// in this session. Banned ones are left out. How many of them were new.
    pub async fn add_peers(
        &self,
        hash: &str,
        torrent: &[u8],
        peers: &[SocketAddr],
    ) -> Result<usize, TorrentError> {
        let added = self.name_peers(hash, peers);
        self.readd(hash, torrent, false).await?;
        Ok(added)
    }

    /// Remember `peers` for `hash` ([`Torrents::named`]); how many were new.
    fn name_peers(&self, hash: &str, peers: &[SocketAddr]) -> usize {
        let mut named = self.named.lock().unwrap();
        let list = named.entry(hash.to_ascii_lowercase()).or_default();
        let before = list.len();
        for p in peers {
            if !list.contains(p) && list.len() < MAX_NAMED_PEERS {
                list.push(*p);
            }
        }
        list.len() - before
    }

    /// The peers to ask first when `hash` is added: `given`, then those named for it, none
    /// banned, each once.
    fn first_peers(&self, hash: &str, given: Vec<SocketAddr>) -> Vec<SocketAddr> {
        let named = self
            .named
            .lock()
            .unwrap()
            .get(&hash.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        let banned = self.banned.read().unwrap();
        let mut out: Vec<SocketAddr> = Vec::new();
        for p in given.into_iter().chain(named) {
            if !banned.contains(&p.ip()) && !out.contains(&p) {
                out.push(p);
            }
        }
        out
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.session.listen_addr()
    }

    pub async fn stop(&self) {
        let mut entries: Vec<_> = self
            .ops
            .lock()
            .unwrap()
            .iter()
            .map(|(h, l)| (h.clone(), l.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut guards = Vec::with_capacity(entries.len());
        for (_, lock) in entries {
            guards.push(lock.lock_owned().await);
        }
        self.watch.close();
        self.session.stop().await;
    }
}

/// Whether a paused torrent's check has stopped: its bytes checked haven't moved for
/// [`CHECK_HALTED_AFTER`].
fn check_halted(checks: &Checks, hash: &str, checked: u64) -> bool {
    let now = std::time::Instant::now();
    let mut checks = checks.lock().unwrap();
    let seen = checks.entry(hash.to_owned()).or_insert((checked, now));
    if seen.0 != checked {
        *seen = (checked, now);
    }
    now.duration_since(seen.1) >= CHECK_HALTED_AFTER
}

/// The bytes there and the size of the files chosen (#2080), what the list and Properties count:
/// librqbit counts whole pieces, so an unticked file inside a piece it shares with a ticked one
/// counts as chosen, and a torrent whose unticked files are small reads as its whole size. None
/// when every file is chosen. Padding files left out; one pass over the files, whatever their
/// number. While it is checked there are no per-file numbers yet (`file_done` empty): the check's
/// count (`checked` of `checking`, every piece of the torrent) is given in the same proportion of
/// the chosen size, so its progress still shows and the size stays the chosen one.
fn chosen_counts(
    h: &librqbit::ManagedTorrent,
    file_done: &[u64],
    checked: u64,
    checking: u64,
) -> Option<(u64, u64)> {
    let chosen = h.only_files()?;
    h.with_metadata(|m| {
        let mut ticked = vec![false; m.file_infos.len()];
        for i in &chosen {
            if let Some(t) = ticked.get_mut(*i) {
                *t = true;
            }
        }
        let (mut done, mut total) = (0u64, 0u64);
        for (i, f) in m.file_infos.iter().enumerate() {
            if ticked[i] && !f.attrs.padding {
                total += f.len;
                done += file_done.get(i).copied().unwrap_or(0).min(f.len);
            }
        }
        if file_done.is_empty() && checking > 0 {
            let part = u128::from(checked.min(checking)) * u128::from(total) / u128::from(checking);
            done = u64::try_from(part).unwrap_or(total);
        }
        (done, total)
    })
    .ok()
}

/// A torrent's numbers now: waits while librqbit holds its state (#693).
fn stats_of(h: &librqbit::ManagedTorrent, hash: &str, checks: &Checks) -> Stats {
    let s = h.stats();
    let live = s.live.as_ref();
    let mib = |m: f64| m * 1024.0 * 1024.0;
    let phase = match s.state {
        // Paused while checking: librqbit stopped the check (it stays Initializing).
        TorrentStatsState::Initializing { paused } => {
            if paused && check_halted(checks, hash, s.progress_bytes) {
                Phase::Paused
            } else {
                Phase::Checking
            }
        }
        TorrentStatsState::Paused => Phase::Paused,
        TorrentStatsState::Error => Phase::Error,
        TorrentStatsState::Live if s.finished => Phase::Finished,
        TorrentStatsState::Live => Phase::Downloading,
    };
    if !matches!(s.state, TorrentStatsState::Initializing { .. }) {
        checks.lock().unwrap().remove(hash);
    }
    let (done, total) = chosen_counts(h, &s.file_progress, s.progress_bytes, s.total_bytes)
        .unwrap_or((s.progress_bytes, s.total_bytes));
    Stats {
        phase,
        checked: (phase == Phase::Checking).then_some(done),
        done,
        total,
        uploaded: s.uploaded_bytes,
        fetched: live.map_or(0, |l| l.snapshot.fetched_bytes),
        down_speed: live.map_or(0.0, |l| mib(l.download_speed.mbps)),
        up_speed: live.map_or(0.0, |l| mib(l.upload_speed.mbps)),
        file_done: s.file_progress.clone(),
        peers_live: live.map_or(0, |l| l.snapshot.peer_stats.live as usize),
        seeds_live: live.map_or(0, |l| l.snapshot.peer_stats.live_seeders as usize),
        peers_seen: live.map_or(0, |l| l.snapshot.peer_stats.seen as usize),
        other_seeds: other_seeds(
            h.tracker_swarm().and_then(|t| t.seeders),
            s.finished,
            live.map_or(0, |l| l.snapshot.peer_stats.seeders_seen),
        ),
        error: s.error.clone(),
    }
}

/// A torrent's files and piece size, from its metadata (which doesn't wait on its state).
fn files_of(h: &librqbit::ManagedTorrent) -> Option<(Vec<FileEntry>, u32)> {
    h.with_metadata(|m| {
        let files = m
            .info
            .iter_file_details()
            .map(|f| FileEntry {
                path: f.filename.to_pathbuf(),
                size: f.len,
                padding: f.attrs().padding,
            })
            .collect::<Vec<_>>();
        (files, m.info.lengths().default_piece_length())
    })
    .ok()
}

fn trackers_of(h: &librqbit::ManagedTorrent) -> Vec<String> {
    let mut t: Vec<String> = h.shared().trackers.iter().map(|u| u.to_string()).collect();
    t.sort();
    t
}

fn peers_of(api: &Api, i: TorrentIdOrHash) -> Vec<Peer> {
    let Ok(snap) = api.api_peer_stats(i, Default::default()) else {
        return Vec::new();
    };
    let mut out: Vec<Peer> = snap
        .peers
        .into_iter()
        .map(|(addr, p)| Peer {
            addr,
            client: p.client_name,
            fetched: p.counters.fetched_bytes,
            uploaded: p.counters.uploaded_bytes,
            kind: p.conn_kind.map(|k| format!("{k:?}").to_lowercase()),
            encrypted: p.encrypted,
            // Its connections in this run, not only the one open now: an address both sides
            // called could be either, so nothing is said of it.
            incoming: p.counters.incoming_connections > 0 && p.counters.connections == 0,
        })
        .collect();
    out.sort_by(|a, b| b.fetched.cmp(&a.fetched).then(a.addr.cmp(&b.addr)));
    out
}

fn web_seeds_of(h: &librqbit::ManagedTorrent) -> Vec<WebSeed> {
    h.live()
        .map(|l| {
            l.web_seed_stats()
                .into_iter()
                .map(|w| WebSeed {
                    url: w.url,
                    fetched: w.fetched_bytes,
                    busy: w.busy,
                    error: w.error,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// [`Stats::other_seeds`]: the most of what the trackers count (this computer left out once
/// it has everything: a tracker that heard so counts it) and the peers seen with every piece.
fn other_seeds(tracker_seeders: Option<u32>, finished: bool, peers_seen_seeding: u32) -> u32 {
    let from_trackers = tracker_seeders.map_or(0, |n| n.saturating_sub(u32::from(finished)));
    from_trackers.max(peers_seen_seeding)
}

fn torrent_hash(torrent: &[u8]) -> Result<String, TorrentError> {
    Ok(check_bytes(torrent)?.0)
}

async fn remove_piece_map(map: &Path) {
    for i in 0..50 {
        if std::fs::remove_file(map).is_ok() || !map.exists() {
            return;
        }
        if i + 1 < 50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    tracing::warn!(
        "torrents: could not remove old piece map at {}",
        map.display()
    );
}

/// Write a piece map back where librqbit has just removed it, for the torrent added again to
/// find. On Windows the old file can stay, delete-pending, until librqbit's writer lets go of
/// it, and the name can't be made again until then: it is tried for up to five seconds. Given
/// up, the pieces it held are only fetched again, but the log says so (#1648).
async fn put_piece_map(map: &Path, bits: &[u8]) {
    put_piece_map_tries(map, bits, 50, Duration::from_millis(100)).await;
}

async fn put_piece_map_tries(map: &Path, bits: &[u8], tries: u32, apart: Duration) -> bool {
    let tmp = map.with_extension("bitv.mdm-tmp");
    let mut last = None;
    for i in 0..tries {
        match replace_file(map, &tmp, bits) {
            Ok(()) => return true,
            Err(e) => last = Some(e),
        }
        if i + 1 < tries {
            tokio::time::sleep(apart).await;
        }
    }
    let _ = std::fs::remove_file(&tmp);
    tracing::warn!(
        "torrents: can't write the piece map back to {} ({}); its pieces will be fetched again",
        map.display(),
        last.map_or_else(|| "not tried".to_owned(), |e| e.to_string())
    );
    false
}

fn pieces_of(api: &Api, i: TorrentIdOrHash) -> Vec<bool> {
    match api.api_dump_haves(i) {
        Ok((bits, len)) => bits.iter().by_vals().take(len as usize).collect(),
        Err(_) => Vec::new(),
    }
}

/// One torrent read now, for the window's [`Torrents::seen`] (its details only when wanted, by
/// [`read_all`]). Waits as [`stats_of`] does.
fn read_one(h: &Handle, hash: &str, checks: &Checks, readding: &Readding) -> watch::Seen {
    watch::Seen {
        stats: held(readding, h, hash, stats_of(h, hash, checks)),
        chosen: h.only_files(),
        handle: Some(h.clone()),
        swarm: None,
    }
}

/// Every torrent of the session read now, by info hash; with its peers, trackers and pieces
/// when `wanted`. On the watch's thread (and once as the session starts): it waits as
/// [`stats_of`] does.
fn read_all(
    session: &Session,
    api: &Api,
    checks: &Checks,
    readding: &Readding,
    wanted: &HashSet<String>,
) -> std::collections::HashMap<String, Arc<watch::Seen>> {
    let all: Vec<(String, Handle)> = session.with_torrents(|all| {
        all.map(|(_, h)| (h.info_hash().as_string(), h.clone()))
            .collect()
    });
    let mut out: std::collections::HashMap<String, watch::Seen> = all
        .into_iter()
        .map(|(hash, h)| {
            let mut seen = read_one(&h, &hash, checks, readding);
            if wanted.contains(&hash) {
                let i = TorrentIdOrHash::Hash(h.info_hash());
                seen.swarm = Some(Swarm {
                    peers: peers_of(api, i),
                    web_seeds: web_seeds_of(&h),
                    trackers: trackers_of(&h),
                    pieces: pieces_of(api, i),
                });
            }
            (hash, seen)
        })
        .collect();
    // Being re-added (still there after `read_one`): out of the session, it reads as before;
    // back but still checked, its pieces too (librqbit has none to show until checked).
    for (hash, b) in readding.lock().unwrap().iter() {
        match out.get_mut(hash) {
            Some(seen) => {
                if b.swarm.is_some() {
                    seen.swarm = b.swarm.clone();
                }
            }
            None => {
                out.insert(
                    hash.clone(),
                    watch::Seen {
                        stats: b.stats(),
                        chosen: b.chosen.clone(),
                        handle: Some(b.handle.clone()),
                        swarm: b.swarm.clone(),
                    },
                );
            }
        }
    }
    out.into_iter().map(|(h, s)| (h, Arc::new(s))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2155: web seeds follow the trackers' rule (no address on this computer or the local
    /// network, HTTP(S) only); a test copy's (`local`) may be on loopback.
    #[test]
    fn web_seeds_keep_to_the_trackers_rule() {
        let u = |s: &str| url::Url::parse(s).unwrap();
        assert!(web_seed_allowed(
            &u("https://mirror.example.org/files/"),
            false,
            false
        ));
        assert!(web_seed_allowed(
            &u("http://93.184.216.34/a.iso"),
            false,
            false
        ));
        assert!(!web_seed_allowed(
            &u("ftp://mirror.example.org/a.iso"),
            false,
            false
        ));
        assert!(!web_seed_allowed(
            &u("http://127.0.0.1:8090/files/"),
            false,
            false
        ));
        assert!(!web_seed_allowed(
            &u("http://192.168.1.10/a.iso"),
            false,
            false
        ));
        assert!(!web_seed_allowed(
            &u("http://[::1]:8090/a.iso"),
            false,
            false
        ));
        assert!(web_seed_allowed(
            &u("http://127.0.0.1:8090/files/"),
            false,
            true
        ));
        assert!(web_seed_allowed(&u("http://[::1]:8090/a.iso"), false, true));
        assert!(!web_seed_allowed(
            &u("http://192.168.1.10/a.iso"),
            false,
            true
        ));
        // This computer and the local network however the address is written, tests or not
        // (loopback only for tests). A name is judged again by the addresses it resolves to
        // (`tracker_http`), on every redirect too.
        for local_too in [false, true] {
            for refused in [
                "http://10.0.0.1/a.iso",
                "http://169.254.169.254/latest/",
                "http://0.0.0.0:8080/",
                "http://[::ffff:192.168.1.10]/a.iso",
                "http://[fe80::1]/a.iso",
                "http://[fd00::1]/a.iso",
                "http://localhost:8090/files/",
                "http://nas.local/files/",
                "http://router.lan/files/",
            ] {
                assert!(
                    !web_seed_allowed(&u(refused), false, local_too),
                    "{refused}"
                );
            }
        }
        for this_computer in [
            "http://2130706433:8090/files/",
            "http://0x7f.1:8090/files/",
            "http://[::ffff:127.0.0.1]:8090/files/",
        ] {
            assert!(
                !web_seed_allowed(&u(this_computer), false, false),
                "{this_computer}"
            );
        }
    }

    /// A torrent's own folder never ends with a dot or a space, however they are mixed: Windows
    /// makes it without them, and the files opened under the name with them aren't found.
    #[test]
    fn a_torrents_folder_ends_with_no_dot_or_space() {
        let file = |path: &str| FileEntry {
            path: path.into(),
            size: 1,
            padding: false,
        };
        let folder = |name: &str| {
            let meta = Meta {
                name: name.into(),
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                files: vec![file("a.bin"), file("b.bin")],
                piece_length: 16 * 1024,
                torrent: Vec::new(),
                peers: Vec::new(),
            };
            let folder = meta.folder_in(Path::new("dl"));
            folder.file_name().unwrap().to_str().unwrap().to_owned()
        };
        assert_eq!(folder("Show ..."), "Show");
        assert_eq!(folder("Vol. 1 ."), "Vol. 1");
        assert_eq!(folder(" Show. . "), "Show");
        assert_eq!(folder("...and a dot. inside"), "...and a dot. inside");
        // Nothing left of the name: the info hash, as for an empty one.
        assert_eq!(folder(". . ."), "0123456789abcdef0123456789abcdef01234567");
    }

    /// Discussion #2746: other seeds are the trackers' count (this computer left out once it
    /// has everything) or the peers seen with the whole torrent, whichever is more.
    #[test]
    fn other_seeds_take_the_larger_count() {
        assert_eq!(other_seeds(None, false, 0), 0);
        assert_eq!(other_seeds(Some(5), false, 2), 5);
        assert_eq!(other_seeds(Some(5), true, 2), 4, "itself left out");
        assert_eq!(other_seeds(Some(0), true, 0), 0);
        assert_eq!(other_seeds(Some(1), true, 3), 3);
    }

    /// Where packets and connections to it came from: a UDP socket (`udp`) or a TCP listener
    /// that answers each connection with `reply`, on 127.0.0.1.
    struct Recorder {
        addr: SocketAddr,
        from: Arc<std::sync::Mutex<Vec<SocketAddr>>>,
    }

    impl Recorder {
        async fn udp() -> Recorder {
            let sock = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let from = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (addr, seen) = (sock.local_addr().unwrap(), from.clone());
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                loop {
                    if let Ok((_, f)) = sock.recv_from(&mut buf).await {
                        seen.lock().unwrap().push(f);
                    }
                }
            });
            Recorder { addr, from }
        }

        async fn tcp(reply: &'static [u8]) -> Recorder {
            let l = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let from = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (addr, seen) = (l.local_addr().unwrap(), from.clone());
            tokio::spawn(async move {
                while let Ok((mut s, f)) = l.accept().await {
                    seen.lock().unwrap().push(f);
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = [0u8; 4096];
                        let _ = s.read(&mut buf).await;
                        let _ = s.write_all(reply).await;
                    });
                }
            });
            Recorder { addr, from }
        }

        fn seen(&self) -> Vec<SocketAddr> {
            self.from.lock().unwrap().clone()
        }
    }

    /// #143: a session bound to an address (Windows' way of holding it to a network adapter)
    /// sends everything from that address: its listener, outgoing peer connections (TCP and uTP,
    /// #1384), the DHT, UDP and HTTP trackers. 127.0.0.2 stands for the adapter's address: Windows and Linux route
    /// all of 127.0.0.0/8 to loopback (macOS only 127.0.0.1, so not there).
    #[cfg(not(target_os = "macos"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_bound_session_sends_only_from_its_address() {
        let bound: std::net::IpAddr = Ipv4Addr::new(127, 0, 0, 2).into();
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 241) as u8).collect();
        std::fs::write(src.join("a.bin"), &data).unwrap();
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let seed_addr = seeder.listen_addr().expect("seeder listens");

        let dht = Recorder::udp().await;
        let udp_tracker = Recorder::udp().await;
        let http_tracker = Recorder::tcp(
            b"HTTP/1.1 200 OK\r\nContent-Length: 27\r\n\r\nd8:intervali1800e5:peers0:e",
        )
        .await;
        let other_peer = Recorder::tcp(b"").await;
        // A peer on UDP only: TCP refused, then uTP's first packet.
        let utp_peer = Recorder::udp().await;
        let leecher = Torrents::start(Config {
            upnp: false,
            lsd: false,
            dht: true,
            dht_bootstrap: Some(vec![dht.addr.to_string()]),
            bind: Some(Bind::Address(bound)),
            require_authorization: false,
            // Its UDP tracker is on loopback.
            local_udp_trackers: true,
            ..Config::new(tmp.path().join("s2"))
        })
        .await
        .unwrap();
        assert_eq!(
            leecher.listen_addr().map(|a| a.ip()),
            Some(bound),
            "it listens on its address only"
        );
        // Loopback trackers straight to the session: MDM's own `add` drops them (#40).
        let out = tmp.path().join("got");
        let added = leecher
            .session
            .add_torrent(
                AddTorrent::from_bytes(torrent.clone()),
                Some(AddTorrentOptions {
                    output_folder: Some(out.to_string_lossy().into_owned()),
                    overwrite: true,
                    initial_peers: Some(vec![seed_addr, other_peer.addr, utp_peer.addr]),
                    trackers: Some(vec![
                        format!("udp://{}/announce", udp_tracker.addr),
                        format!("http://{}/announce", http_tracker.addr),
                    ]),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let h2 = added.into_handle().unwrap().info_hash().as_string();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let done = leecher.stats(&h2).unwrap().phase == Phase::Finished;
            let all = [&dht, &udp_tracker, &http_tracker, &other_peer, &utp_peer]
                .iter()
                .all(|r| !r.seen().is_empty());
            if done && all {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "done {done}; dht {:?} udp {:?} http {:?} peer {:?} uTP peer {:?}",
                dht.seen(),
                udp_tracker.seen(),
                http_tracker.seen(),
                other_peer.seen(),
                utp_peer.seen()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // One file: librqbit writes it straight into the folder.
        let file = [out.join("a.bin"), out.join("set").join("a.bin")]
            .into_iter()
            .find(|p| p.exists())
            .expect("the file was written");
        assert_eq!(std::fs::read(file).unwrap(), data);
        for (what, r) in [
            ("the DHT", &dht),
            ("the UDP tracker", &udp_tracker),
            ("the HTTP tracker", &http_tracker),
            ("a peer", &other_peer),
            ("a uTP peer", &utp_peer),
        ] {
            let seen = r.seen();
            assert!(
                seen.iter().all(|f| f.ip() == bound),
                "{what} was reached from {seen:?}, not only from {bound}"
            );
            eprintln!("#143: {what} reached from {seen:?}");
        }
        seeder.stop().await;
        leecher.stop().await;
    }

    /// #143: through a SOCKS5 proxy (Torrent settings), the proxy is reached from the bound
    /// address too, for peers and HTTP trackers alike.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_bound_session_reaches_its_proxy_from_its_address() {
        let bound: std::net::IpAddr = Ipv4Addr::new(127, 0, 0, 2).into();
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![1u8; 20_000]).unwrap();
        let torrent = make_torrent(&src).await;
        // It answers nothing: what matters is where the connections come from.
        let proxy = Recorder::tcp(b"").await;
        let t = Torrents::start(Config {
            upnp: false,
            lsd: false,
            dht: false,
            proxy: Some(format!("socks5://{}", proxy.addr)),
            bind: Some(Bind::Address(bound)),
            require_authorization: false,
            ..Config::new(tmp.path().join("s"))
        })
        .await
        .unwrap();
        t.session
            .add_torrent(
                AddTorrent::from_bytes(torrent),
                Some(AddTorrentOptions {
                    output_folder: Some(tmp.path().join("got").to_string_lossy().into_owned()),
                    overwrite: true,
                    initial_peers: Some(vec![SocketAddr::from((Ipv4Addr::new(10, 9, 8, 7), 6881))]),
                    trackers: Some(vec!["http://192.0.2.9/announce".into()]),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while proxy.seen().len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "the proxy saw {:?}",
                proxy.seen()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let seen = proxy.seen();
        assert!(seen.iter().all(|f| f.ip() == bound), "{seen:?}");
        eprintln!("#143: the proxy reached from {seen:?}");
        t.stop().await;
    }

    /// A UDP tracker whose address, or whose name once looked up (`localhost`), is on this
    /// computer is sent nothing, while the same session's HTTP tracker is asked (it is given to
    /// the session straight, as an address: MDM's own `add` drops trackers on loopback, #40).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_udp_tracker_on_this_computer_is_sent_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![5u8; 50_000]).unwrap();
        let torrent = make_torrent(&src).await;
        let by_address = Recorder::udp().await;
        let by_name = Recorder::udp().await;
        let http_tracker = Recorder::tcp(
            b"HTTP/1.1 200 OK\r\nContent-Length: 27\r\n\r\nd8:intervali1800e5:peers0:e",
        )
        .await;
        let t = Torrents::start(Config {
            upnp: false,
            lsd: false,
            dht: false,
            listen_ip: Some(Ipv4Addr::LOCALHOST.into()),
            require_authorization: false,
            ..Config::new(tmp.path().join("s"))
        })
        .await
        .unwrap();
        let out = tmp.path().join("got");
        t.session
            .add_torrent(
                AddTorrent::from_bytes(torrent),
                Some(AddTorrentOptions {
                    output_folder: Some(out.to_string_lossy().into_owned()),
                    overwrite: true,
                    trackers: Some(vec![
                        format!("udp://{}/announce", by_address.addr),
                        format!("udp://localhost:{}/announce", by_name.addr.port()),
                        format!("http://{}/announce", http_tracker.addr),
                    ]),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while http_tracker.seen().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the HTTP tracker wasn't asked"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The trackers are asked together, so a UDP announce would be on its way by now; the
        // wait can only let one more arrive, never fail the test.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(by_address.seen().is_empty(), "{:?}", by_address.seen());
        assert!(by_name.seen().is_empty(), "{:?}", by_name.seen());
        t.stop().await;
    }

    /// #143: bound to an address no adapter has (the adapter disconnected): the session doesn't
    /// start, says why, and nothing was sent; without a listener and a DHT as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gone_address_sends_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        // TEST-NET-1 (RFC 5737): no adapter has it.
        let gone: std::net::IpAddr = Ipv4Addr::new(192, 0, 2, 1).into();
        let dht = Recorder::udp().await;
        for (n, (listen, dht_on)) in [(true, true), (false, false)].into_iter().enumerate() {
            let started = Torrents::start(Config {
                upnp: false,
                lsd: false,
                listen,
                dht: dht_on,
                dht_bootstrap: Some(vec![dht.addr.to_string()]),
                bind: Some(Bind::Address(gone)),
                require_authorization: false,
                ..Config::new(tmp.path().join(format!("s{n}")))
            })
            .await;
            let Err(TorrentError::Engine(why)) = started else {
                panic!("started bound to an address that isn't there");
            };
            assert!(why.contains("bind"), "says why: {why}");
            eprintln!("#143: listen {listen}, DHT {dht_on}: {why}");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(dht.seen().is_empty(), "nothing was sent");
    }

    #[test]
    fn magnets_are_recognised() {
        assert!(matches!(
            Source::magnet("  MAGNET:?xt=urn:btih:abc"),
            Some(Source::Magnet(_))
        ));
        assert!(Source::magnet("https://x/y.torrent").is_none());
        assert!(Source::magnet("magnet").is_none());
    }

    /// A piece map with `have` set, of `pieces` bits, as librqbit writes it.
    fn map_of(pieces: usize, have: &[usize]) -> Vec<u8> {
        let mut map = vec![0u8; pieces.div_ceil(8)];
        for &p in have {
            map[p / 8] |= 0x80 >> (p % 8);
        }
        map
    }

    /// #1624: each file has its share of each piece there, pieces across two files counted in
    /// both, the last piece shorter.
    #[test]
    fn file_done_counts_each_file_s_share_of_the_pieces_there() {
        // Pieces of 10: a = 0..25 (pieces 0-2), b = 25..30 (piece 2), c = 30..47 (3-4, the
        // last one 7 bytes), an empty file at 47.
        let sizes = [25, 5, 17, 0];
        assert_eq!(
            file_done_of(&sizes, 10, &map_of(5, &[0, 1, 2, 3, 4])),
            Some(vec![25, 5, 17, 0])
        );
        assert_eq!(
            file_done_of(&sizes, 10, &map_of(5, &[])),
            Some(vec![0, 0, 0, 0])
        );
        // Piece 2 is a's last 5 bytes and all of b; the last piece is c's last 7.
        assert_eq!(
            file_done_of(&sizes, 10, &map_of(5, &[2, 4])),
            Some(vec![5, 5, 7, 0])
        );
        assert_eq!(
            file_done_of(&sizes, 10, &map_of(5, &[1])),
            Some(vec![10, 0, 0, 0])
        );
        // An empty file in the middle of a piece has none of it.
        assert_eq!(
            file_done_of(&[5, 0, 5], 10, &map_of(1, &[0])),
            Some(vec![5, 0, 5])
        );
    }

    /// A big file with one piece there has that piece, whatever its length on disk.
    #[test]
    fn file_done_of_a_big_file_with_one_piece() {
        let piece = 16 * 1024;
        let sizes = [64 * 1024, 1024 * 1024];
        let have: Vec<usize> = (0..4).chain([4 + 30]).collect();
        assert_eq!(
            file_done_of(&sizes, piece, &map_of(68, &have)),
            Some(vec![64 * 1024, piece])
        );
    }

    /// A map that can't be this torrent's, or no piece size: nothing is said.
    #[test]
    fn file_done_of_needs_a_bit_for_each_piece() {
        // 47 bytes in pieces of 10: 5 pieces, one byte of map.
        assert_eq!(file_done_of(&[47], 10, &[]), None);
        assert!(file_done_of(&[47], 10, &[0xff]).is_some());
        // 90 bytes: 9 pieces, two bytes.
        assert_eq!(file_done_of(&[90], 10, &[0xff]), None);
        assert_eq!(file_done_of(&[90], 10, &[0xff, 0x80]), Some(vec![90]));
        assert_eq!(file_done_of(&[47], 0, &[0xff]), None);
        assert_eq!(file_done_from_map(b"not a torrent", &[0xff]), None);
    }

    /// #1624: out of the session, the saved piece map gives each file what the session showed
    /// for it, a full-length file with few good pieces included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_saved_piece_map_gives_the_session_s_file_numbers() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..40 * 1024u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..100 * 1024u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let torrent = make_torrent(&src).await;
        let order: Vec<u64> = files_from_bytes(&torrent)
            .unwrap()
            .iter()
            .map(|f| f.size)
            .collect();
        // The copy: the first file whole, the second at its full length (as the engine makes
        // a file) with only its first 20 KiB.
        let out = tmp.path().join("out").join("set");
        std::fs::create_dir_all(&out).unwrap();
        let entries = files_from_bytes(&torrent).unwrap();
        for (i, f) in entries.iter().enumerate() {
            let data = if f.path.ends_with("a.bin") { &a } else { &b };
            let mut kept = data.clone();
            if i == entries.len() - 1 {
                kept[20 * 1024..].fill(0);
            }
            std::fs::write(out.join(&f.path), &kept).unwrap();
        }
        let state = tmp.path().join("state");
        let t = Torrents::start(offline(&state)).await.unwrap();
        let hash = t.add(&torrent, &out, None, Vec::new(), true).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while t.stats(&hash).unwrap().phase == Phase::Checking {
            assert!(std::time::Instant::now() < deadline, "never checked");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let seen = t.stats(&hash).unwrap().file_done;
        t.stop().await;
        assert!(
            seen[entries.len() - 1] < order[entries.len() - 1],
            "{seen:?}"
        );
        assert!(seen[0] > 0, "{seen:?}");
        let map = std::fs::read(piece_map_file(&state.join("session"), &hash)).unwrap();
        assert_eq!(file_done_from_map(&torrent, &map), Some(seen));
    }

    /// #2738: a peer added by hand is asked at once (the torrent had none: no trackers, no DHT),
    /// and a banned one never, even when it is handed over; lifted, it is asked again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_added_by_hand_is_asked_at_once_and_a_banned_one_never() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        let data: Vec<u8> = (0..300_000).map(|n| (n % 251) as u8).collect();
        std::fs::write(source.join("a.bin"), &data).unwrap();
        std::fs::write(source.join("b.bin"), vec![5u8; 50_000]).unwrap();
        let bytes = make_torrent(&source).await;
        let seed = Torrents::start(offline(&tmp.path().join("seed")))
            .await
            .unwrap();
        let hash = seed
            .add(&bytes, &source, None, Vec::new(), false)
            .await
            .unwrap();
        until("the seed has it all", 15, || {
            seed.stats(&hash).is_ok_and(|s| s.phase == Phase::Finished)
        })
        .await;
        let at = seed.listen_addr().unwrap();

        // No peer: nothing comes.
        let t = Torrents::start(offline(&tmp.path().join("one")))
            .await
            .unwrap();
        let out = tmp.path().join("out-one");
        t.add(&bytes, &out, None, Vec::new(), false).await.unwrap();
        until("it runs", 15, || {
            t.stats(&hash).is_ok_and(|s| s.phase == Phase::Downloading)
        })
        .await;
        assert_eq!(t.stats(&hash).unwrap().done, 0);
        // Added by hand: asked at once, and the torrent goes on to the end.
        assert_eq!(t.add_peers(&hash, &bytes, &[at, at]).await.unwrap(), 1);
        assert_eq!(t.add_peers(&hash, &bytes, &[at]).await.unwrap(), 0, "known");
        finishes(&t, &hash, "from the peer added").await;
        assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), data);
        t.stop().await;

        // Banned while the session runs (by its address, whatever its port): not asked, even
        // handed over directly.
        let t = Torrents::start(offline(&tmp.path().join("two")))
            .await
            .unwrap();
        t.set_banned(&[at.ip()]);
        assert!(t.is_banned(at.ip()));
        let out = tmp.path().join("out-two");
        t.add(&bytes, &out, None, vec![at], false).await.unwrap();
        t.add_peers(&hash, &bytes, &[at]).await.unwrap();
        until("it runs", 15, || {
            t.stats(&hash).is_ok_and(|s| s.phase == Phase::Downloading)
        })
        .await;
        // sleep-ok: nothing may come in this time; there's no event for "never".
        tokio::time::sleep(Duration::from_secs(2)).await;
        let s = t.stats(&hash).unwrap();
        assert_eq!((s.done, s.peers_live), (0, 0), "a banned peer was asked");
        // Lifted: the next add asks it (the peers named for the torrent are kept).
        t.set_banned(&[]);
        t.readd(&hash, &bytes, false).await.unwrap();
        finishes(&t, &hash, "once the ban is lifted").await;
        t.stop().await;

        // A session started with the ban has it in its blocklist: not asked either.
        let t = Torrents::start(Config {
            banned: vec![at.ip()],
            ..offline(&tmp.path().join("three"))
        })
        .await
        .unwrap();
        t.add(
            &bytes,
            &tmp.path().join("out-three"),
            None,
            Vec::new(),
            false,
        )
        .await
        .unwrap();
        t.add_peers(&hash, &bytes, &[at]).await.unwrap();
        // sleep-ok: nothing may come in this time; there's no event for "never".
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(t.stats(&hash).unwrap().done, 0, "a banned peer was asked");
        t.stop().await;
        seed.stop().await;
    }

    /// #2738: the peers a magnet link names (`x.pe`) are asked for its list of files (the swarm
    /// has no tracker, and no DHT here), and again when it starts: it downloads from them alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_magnets_named_peers_are_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("a.bin"), vec![3u8; 120_000]).unwrap();
        std::fs::write(source.join("b.bin"), vec![4u8; 30_000]).unwrap();
        let bytes = make_torrent(&source).await;
        let seed = Torrents::start(offline(&tmp.path().join("seed")))
            .await
            .unwrap();
        let hash = seed
            .add(&bytes, &source, None, Vec::new(), false)
            .await
            .unwrap();
        until("the seed has it all", 15, || {
            seed.stats(&hash).is_ok_and(|s| s.phase == Phase::Finished)
        })
        .await;
        let at = seed.listen_addr().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("leech")))
            .await
            .unwrap();
        let link = format!("magnet:?xt=urn:btih:{hash}&dn=set&x.pe={at}");
        let meta = t
            .metadata(
                &Source::magnet(&link).unwrap(),
                Duration::from_secs(20),
                None,
            )
            .await
            .unwrap();
        assert_eq!(meta.info_hash, hash);
        assert!(meta.peers.contains(&at), "{:?}", meta.peers);
        let out = tmp.path().join("out");
        t.add(&meta.torrent, &out, None, Vec::new(), false)
            .await
            .unwrap();
        until("it downloads from the link's peer", 30, || {
            t.stats(&hash).is_ok_and(|s| s.phase == Phase::Finished)
        })
        .await;
        assert_eq!(
            std::fs::read(out.join("a.bin")).unwrap(),
            vec![3u8; 120_000]
        );
        t.stop().await;
        seed.stop().await;
    }

    /// #2155: the web seeds a magnet link names (`ws=`) are used as a .torrent's `url-list` is:
    /// with the peer its list of files came from gone, it downloads from its web server alone.
    /// One on the local network isn't used.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_magnets_web_seeds_are_used() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        let data: Vec<u8> = (0..120_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(source.join("a.bin"), &data).unwrap();
        let bytes = make_torrent(&source).await;

        // The web seed: answers every request with the range asked for.
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = data.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&req).to_ascii_lowercase();
                    let (from, to) = req
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes=")?.split_once('-'))
                        .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))
                        .unwrap();
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{}\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        to + 1 - from
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body[from..=to]).await;
                });
            }
        });

        let seed = Torrents::start(offline(&tmp.path().join("seed")))
            .await
            .unwrap();
        let hash = seed
            .add(&bytes, &source, None, Vec::new(), false)
            .await
            .unwrap();
        until("the seed has it all", 15, || {
            seed.stats(&hash).is_ok_and(|s| s.phase == Phase::Finished)
        })
        .await;
        let at = seed.listen_addr().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("leech")))
            .await
            .unwrap();
        let link = format!(
            "magnet:?xt=urn:btih:{hash}&dn=set&x.pe={at}&ws=http%3A%2F%2F10.0.0.1%2Ff%2F\
             &ws=http%3A%2F%2F127.0.0.1%3A{port}%2Ff%2F"
        );
        let meta = t
            .metadata(
                &Source::magnet(&link).unwrap(),
                Duration::from_secs(20),
                None,
            )
            .await
            .unwrap();
        seed.stop().await;
        let out = tmp.path().join("out");
        t.add(&meta.torrent, &out, None, Vec::new(), false)
            .await
            .unwrap();
        until("it downloads from the link's web seed", 30, || {
            t.stats(&hash).is_ok_and(|s| s.phase == Phase::Finished)
        })
        .await;
        assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), data);
        let used = web_seeds_of(&t.session.get(id(&hash).unwrap()).unwrap());
        let used: Vec<&str> = used.iter().map(|w| w.url.as_str()).collect();
        assert_eq!(used, [format!("http://127.0.0.1:{port}/f/")]);
        t.stop().await;
    }

    /// The peers banned by hand join the blocklist the session reads (so they are refused when
    /// they connect), after its own ranges; none banned, the blocklist is read as it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn banned_peers_are_added_to_the_blocklist_the_session_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let list = tmp.path().join("list.p2p");
        std::fs::write(&list, "mdm:203.0.113.0-203.0.113.255").unwrap();
        let cfg = Config {
            blocklist: Some(list.clone()),
            ..offline(&tmp.path().join("state"))
        };
        assert_eq!(with_banned(&cfg), Some(list.clone()));
        let cfg = Config {
            banned: vec![
                "198.51.100.7".parse().unwrap(),
                "2001:db8::9".parse().unwrap(),
            ],
            ..cfg
        };
        let file = with_banned(&cfg).unwrap();
        assert_eq!(file, cfg.state_dir.join(BANNED_FILE));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "mdm:203.0.113.0-203.0.113.255\nbanned:198.51.100.7-198.51.100.7\n\
             banned:2001:db8::9-2001:db8::9\n"
        );
        // librqbit reads it: the session starts.
        let t = Torrents::start(cfg).await.unwrap();
        t.stop().await;
    }

    /// A torrent of `dir`'s files, made by librqbit.
    async fn make_torrent(dir: &Path) -> Vec<u8> {
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
        let made = librqbit::create_torrent(
            dir,
            librqbit::CreateTorrentOptions {
                name: Some("set"),
                trackers: Vec::new(),
                piece_length: Some(16 * 1024),
            },
            &spawner,
        )
        .await
        .unwrap();
        made.as_bytes().unwrap().to_vec()
    }

    fn offline(state: &Path) -> Config {
        Config {
            dht: false,
            offline: true,
            require_authorization: false,
            ..Config::new(state.to_owned())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorized_storage_refuses_unticked_foreign_files_before_resizing_anything() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let output = tmp.path().join("output");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(source.join("README.txt"), b"torrent README").unwrap();
        std::fs::write(source.join("selected.bin"), b"torrent payload").unwrap();
        let bytes = make_torrent(&source).await;
        let foreign = output.join("README.txt");
        let user_data = b"the person's own README must keep every byte";
        std::fs::write(&foreign, user_data).unwrap();
        let selected = output.join("selected.bin");
        std::fs::write(
            &selected,
            b"authorized but untouched until every path is checked",
        )
        .unwrap();
        let mut config = offline(&tmp.path().join("state"));
        config.require_authorization = true;
        let session = config.state_dir.join("session");
        let t = Torrents::start(config).await.unwrap();
        let meta = t
            .metadata(&Source::File(bytes.clone()), Duration::from_secs(5), None)
            .await
            .unwrap();
        let index = meta
            .files
            .iter()
            .position(|f| f.path == Path::new("selected.bin"))
            .unwrap();
        authorized_storage::authorize(
            &session,
            &meta.info_hash,
            &output,
            vec![authorized_storage::PreparedFile {
                index,
                path: selected.clone(),
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&selected)
                    .unwrap(),
            }],
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        if let Ok(hash) = t
            .add(&bytes, &output, Some(vec![index]), Vec::new(), false)
            .await
        {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while t.stats(&hash).unwrap().phase != Phase::Error {
                assert!(
                    std::time::Instant::now() < until,
                    "unauthorized storage was not refused"
                );
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
        t.stop().await;
        assert_eq!(std::fs::read(foreign).unwrap(), user_data);
        assert_eq!(
            std::fs::read(selected).unwrap(),
            b"authorized but untouched until every path is checked"
        );
        authorized_storage::forget(&session, &meta.info_hash);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorized_storage_writes_to_the_verified_handle_after_a_name_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let output = tmp.path().join("output");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        let data: Vec<u8> = (0..200_000).map(|n| (n % 241) as u8).collect();
        std::fs::write(source.join("cover.jpg"), &data).unwrap();
        let bytes = make_torrent(&source).await;
        let seed = Torrents::start(offline(&tmp.path().join("seed")))
            .await
            .unwrap();
        let hash = seed
            .add(&bytes, &source, None, Vec::new(), false)
            .await
            .unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(15);
        while seed.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < until);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let path = output.join("cover.jpg");
        std::fs::write(&path, b"not the torrent contents yet").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let retained = output.join("original-owned-object");
        std::fs::rename(&path, &retained).unwrap();
        let user_data = b"a different file that took the original name";
        std::fs::write(&path, user_data).unwrap();
        let mut config = offline(&tmp.path().join("leecher"));
        config.require_authorization = true;
        let session = config.state_dir.join("session");
        authorized_storage::authorize(
            &session,
            &hash,
            &output,
            vec![authorized_storage::PreparedFile {
                index: 0,
                path: path.clone(),
                file,
            }],
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let t = Torrents::start(config).await.unwrap();
        t.add(
            &bytes,
            &output,
            None,
            vec![seed.listen_addr().unwrap()],
            false,
        )
        .await
        .unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(15);
        while t.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(
                std::time::Instant::now() < until,
                "authorized transfer did not finish"
            );
            assert_ne!(t.stats(&hash).unwrap().phase, Phase::Error);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        t.stop().await;
        seed.stop().await;
        assert_eq!(std::fs::read(path).unwrap(), user_data);
        assert_eq!(std::fs::read(retained).unwrap(), data);
        authorized_storage::forget(&session, &hash);
    }

    /// The session restore at start opens every saved torrent before the app has said anything
    /// about it. With authorization required, that open is refused: a file the person put in a
    /// stopped torrent's place while MDM was closed is not cut or filled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_at_start_never_touches_a_file_it_was_not_given() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let output = tmp.path().join("output");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(source.join("README.txt"), vec![7u8; 40_000]).unwrap();
        std::fs::write(source.join("b.bin"), vec![9u8; 40_000]).unwrap();
        let bytes = make_torrent(&source).await;
        let state = tmp.path().join("state");
        // A session that knows the torrent, stopped.
        let first = Torrents::start(offline(&state)).await.unwrap();
        let hash = first
            .add(&bytes, &output, None, Vec::new(), true)
            .await
            .unwrap();
        first.stop().await;
        // The person's own file takes the place of one of its files while MDM is closed.
        let theirs = b"my own notes, shorter than the torrent's file";
        std::fs::write(output.join("README.txt"), theirs).unwrap();
        let mut config = offline(&state);
        config.require_authorization = true;
        let restored = Torrents::start(config).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            std::fs::read(output.join("README.txt")).unwrap() == theirs,
            "the person's file was changed"
        );
        println!(
            "restored: has={} stats={:?}",
            restored.has(&hash),
            restored.stats(&hash).map(|s| s.phase)
        );
        restored.stop().await;
        assert!(
            std::fs::read(output.join("README.txt")).unwrap() == theirs,
            "the person's file was changed"
        );
    }

    /// Recheck or a file choice of a torrent that is not in the session adds it, and adding
    /// opens every file at its path and sets its length. An add the app forgot to prepare (no
    /// grant) must not touch the person's file: the guard is in the storage, not in each caller.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_add_without_a_grant_never_touches_a_file_at_its_path() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let output = tmp.path().join("output");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(source.join("README.txt"), vec![7u8; 40_000]).unwrap();
        std::fs::write(source.join("b.bin"), vec![9u8; 40_000]).unwrap();
        let bytes = make_torrent(&source).await;
        let theirs = b"my own notes".to_vec();
        std::fs::write(output.join("README.txt"), &theirs).unwrap();
        let mut config = offline(&tmp.path().join("state"));
        config.require_authorization = true;
        let t = Torrents::start(config).await.unwrap();
        for (selected, paused) in [(None, true), (Some(vec![1usize]), false)] {
            let _ = t.add(&bytes, &output, selected, Vec::new(), paused).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(
                std::fs::read(output.join("README.txt")).unwrap() == theirs,
                "the person's file was changed"
            );
            assert!(
                !output.join("b.bin").exists(),
                "the engine made a file nobody recorded"
            );
        }
        t.stop().await;
    }

    /// A re-add (Recheck of a torrent in the session, a file choice, a tracker change) opens the
    /// storage again: it asks the grant again, and a file swapped meanwhile is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_readd_asks_again_and_a_file_swapped_meanwhile_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let output = tmp.path().join("output");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(source.join("README.txt"), vec![7u8; 40_000]).unwrap();
        std::fs::write(source.join("b.bin"), vec![9u8; 40_000]).unwrap();
        let bytes = make_torrent(&source).await;
        let mut config = offline(&tmp.path().join("state"));
        config.require_authorization = true;
        let session = config.state_dir.join("session");
        let t = Torrents::start(config).await.unwrap();
        let meta = t
            .metadata(&Source::File(bytes.clone()), Duration::from_secs(5), None)
            .await
            .unwrap();
        // The app's own files, made empty and handed over.
        let handles: Vec<_> = meta
            .files
            .iter()
            .enumerate()
            .map(|(index, f)| {
                let path = output.join(&f.path);
                authorized_storage::PreparedFile {
                    index,
                    file: std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .unwrap(),
                    path,
                }
            })
            .collect();
        // Every later open asks again; the app answers by checking the files, here: refusing.
        authorized_storage::authorize(
            &session,
            &meta.info_hash,
            &output,
            handles,
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let hash = t
            .add(&bytes, &output, None, Vec::new(), true)
            .await
            .unwrap();
        // The person swaps one of them for their own while it sits in the session.
        let readme = output.join("README.txt");
        std::fs::rename(&readme, tmp.path().join("original-object")).unwrap();
        let theirs = b"my own notes".to_vec();
        std::fs::write(&readme, &theirs).unwrap();
        let _ = t.readd(&hash, &bytes, true).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            std::fs::read(&readme).unwrap() == theirs,
            "the person's file was changed"
        );
        t.stop().await;
        authorized_storage::forget(&session, &meta.info_hash);
    }

    /// A finished torrent is not restored when MDM starts (the engine opens only what the app
    /// has checked), so the app checks it and adds it again: it is back in the session, finished
    /// from its files as they are, none of them changed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_finished_torrent_is_shared_again_after_a_restart_once_it_is_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let output = tmp.path().join("output");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(source.join("a.bin"), vec![3u8; 40_000]).unwrap();
        std::fs::write(source.join("b.bin"), vec![5u8; 40_000]).unwrap();
        let bytes = make_torrent(&source).await;
        let state = tmp.path().join("state");
        let session = state.join("session");
        let handed = |t: Meta| -> Vec<authorized_storage::PreparedFile> {
            t.files
                .iter()
                .enumerate()
                .map(|(index, f)| {
                    let path = output.join(&f.path);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    authorized_storage::PreparedFile {
                        index,
                        file: std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .create(true)
                            .truncate(false)
                            .open(&path)
                            .unwrap(),
                        path,
                    }
                })
                .collect()
        };
        // The person's finished download: its files are all there.
        let mut config = offline(&state);
        config.require_authorization = true;
        let t = Torrents::start(config).await.unwrap();
        let meta = t
            .metadata(&Source::File(bytes.clone()), Duration::from_secs(5), None)
            .await
            .unwrap();
        for f in &meta.files {
            let to = output.join(&f.path);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(source.join(&f.path), to).unwrap();
        }
        let hash = meta.info_hash.clone();
        let finished = |t: &Torrents| t.stats(&hash).is_ok_and(|s| s.phase == Phase::Finished);
        authorized_storage::authorize(
            &session,
            &hash,
            &output,
            handed(meta.clone()),
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        t.add(&bytes, &output, None, Vec::new(), false)
            .await
            .unwrap();
        for _ in 0..100 {
            if finished(&t) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(finished(&t), "finished from the files it was given");
        t.stop().await;
        authorized_storage::forget(&session, &hash);
        // MDM starts again: nothing is checked yet, so the engine takes nothing back.
        let mut config = offline(&state);
        config.require_authorization = true;
        let t = Torrents::start(config).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!t.has(&hash), "restored without anyone checking its files");
        // The app checks them and adds it again.
        authorized_storage::authorize(
            &session,
            &hash,
            &output,
            handed(meta.clone()),
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        t.add(&bytes, &output, None, Vec::new(), false)
            .await
            .unwrap();
        for _ in 0..100 {
            if t.has(&hash) && finished(&t) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(t.has(&hash) && finished(&t), "shared again, finished");
        for (name, byte) in [("a.bin", 3u8), ("b.bin", 5u8)] {
            let data =
                std::fs::read(output.join(&meta.files[0].path).with_file_name(name)).unwrap();
            assert!(
                data.len() == 40_000 && data.iter().all(|b| *b == byte),
                "{name} changed"
            );
        }
        t.stop().await;
        authorized_storage::forget(&session, &hash);
    }

    /// A .torrent with one 5-byte file at `folder/<name>`, written by hand (librqbit makes only
    /// valid ones).
    fn torrent_naming(name: &str) -> Vec<u8> {
        let mut t = b"d4:infod5:filesld6:lengthi5e4:pathl6:folder".to_vec();
        t.extend(format!("{}:{name}", name.len()).bytes());
        t.extend(b"eee4:name4:test12:piece lengthi16384e6:pieces20:");
        t.extend([0u8; 20]);
        t.extend(b"ee");
        t
    }

    /// #2077 (and #40): a name a disk can't hold as it is no longer refuses the torrent: it is
    /// listed, and added, under a plain name for this system. Two names that become one are
    /// still refused, and nothing is written for them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn names_a_disk_cant_hold_are_made_plain() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        let mut cases = vec![
            ("a\\b.bin", "a_b.bin"),
            ("x/y.bin", "x_y.bin"),
            ("tab\there.bin", "tab_here.bin"),
        ];
        if cfg!(windows) {
            cases.extend([
                ("Q:mdm-test.bin", "Q_mdm-test.bin"),
                ("x.bin:hidden", "x.bin_hidden"),
                ("NUL.txt", "_NUL.txt"),
                ("trailing. ", "trailing"),
            ]);
        } else {
            cases.extend([("Movie: Part 2?.mkv", "Movie: Part 2?.mkv")]);
        }
        for (raw, plain) in cases {
            let bytes = torrent_naming(raw);
            let listed = t
                .metadata(&Source::File(bytes.clone()), Duration::from_secs(5), None)
                .await
                .unwrap_or_else(|e| panic!("{raw:?}: {e:?}"));
            assert_eq!(
                listed.files[0].path,
                Path::new("folder").join(plain),
                "{raw:?}"
            );
            assert_eq!(
                files_from_bytes(&bytes).unwrap()[0].path,
                Path::new("folder").join(plain)
            );
        }
        // `a/b.bin` and `a_b.bin` would be one file: refused, listed or added.
        let mut twins = b"d4:infod5:filesl".to_vec();
        for name in ["a/b.bin", "a_b.bin"] {
            twins.extend(format!("d6:lengthi5e4:pathl{}:{name}ee", name.len()).bytes());
        }
        twins.extend(b"e4:name4:test12:piece lengthi16384e6:pieces20:");
        twins.extend([0u8; 20]);
        twins.extend(b"ee");
        let out = tmp.path().join("out");
        assert!(
            t.metadata(&Source::File(twins.clone()), Duration::from_secs(5), None)
                .await
                .is_err()
        );
        assert!(t.add(&twins, &out, None, Vec::new(), false).await.is_err());
        assert!(!out.exists(), "nothing was written");
        // A `..` is still refused: never a path out of the folder.
        assert!(
            t.metadata(
                &Source::File(torrent_naming("..")),
                Duration::from_secs(5),
                None
            )
            .await
            .is_err()
        );
        t.stop().await;
    }

    /// #2077: a torrent whose names hold a separator inside one name (`a\b.mkv`, a folder `x/y`),
    /// a control character and, on Windows, a reserved character is downloaded whole from a
    /// seeder, under plain names, all inside its folder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_with_separators_in_its_names_downloads_under_plain_names() {
        let tmp = tempfile::tempdir().unwrap();
        // The seeder's files are where it looks for them: at the plain names.
        let src = tmp.path().join("seed").join("set");
        let mut files: Vec<(PathBuf, Vec<u8>)> = vec![
            (
                PathBuf::from("a_b.mkv"),
                (0..40_000u32).map(|i| (i % 251) as u8).collect(),
            ),
            (
                ["dir", "x_y", "f.bin"].iter().collect(),
                (0..30_001u32).map(|i| (i % 13) as u8).collect(),
            ),
            (PathBuf::from("tab_x.txt"), b"a tab in its name".to_vec()),
        ];
        if cfg!(windows) {
            files.push((PathBuf::from("What_ Why_.txt"), b"two questions".to_vec()));
        }
        for (path, bytes) in &files {
            let path = src.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        // The names as a tool may write them: the same lengths, so only the names change.
        let mut torrent = make_torrent(&src).await;
        let mut rename = |from: &[u8], to: &[u8]| {
            assert_eq!(from.len(), to.len());
            let at = torrent
                .windows(from.len())
                .position(|w| w == from)
                .expect("name in the torrent");
            torrent[at..at + from.len()].copy_from_slice(to);
        };
        rename(b"7:a_b.mkv", b"7:a\\b.mkv");
        rename(b"3:x_y", b"3:x/y");
        rename(b"9:tab_x.txt", b"9:tab\tx.txt");
        if cfg!(windows) {
            rename(b"14:What_ Why_.txt", b"14:What? Why:.txt");
        }

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        wait_for(&seeder, &hash, "seeder checked", 20, |s| {
            s.phase == Phase::Finished
        })
        .await;
        let addr = seeder.listen_addr().expect("seeder listens");

        let leecher = Torrents::start(offline(&tmp.path().join("s2")))
            .await
            .unwrap();
        let meta = leecher
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let got = tmp.path().join("got");
        let out = meta.folder_in(&got);
        let h2 = leecher
            .add(&torrent, &out, None, vec![addr], false)
            .await
            .unwrap();
        wait_for(&leecher, &h2, "downloaded", 30, |s| {
            s.phase == Phase::Finished
        })
        .await;
        for (path, bytes) in &files {
            assert_eq!(&std::fs::read(out.join(path)).unwrap(), bytes, "{path:?}");
        }
        // Nothing beside the torrent's own folder, and in it only its files.
        let beside: Vec<_> = std::fs::read_dir(&got).unwrap().collect();
        assert_eq!(beside.len(), 1, "{beside:?}");
        let mut written = Vec::new();
        let mut dirs = vec![out.clone()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else {
                    written.push(p.strip_prefix(&out).unwrap().to_owned());
                }
            }
        }
        written.sort();
        let mut want: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
        want.sort();
        assert_eq!(written, want);
        leecher.stop().await;
        seeder.stop().await;
    }

    /// A single-file .torrent of `length` bytes in pieces of `piece` bytes, with `hashes` bytes
    /// of piece hashes.
    fn torrent_with_pieces(length: u64, piece: u64, hashes: usize) -> Vec<u8> {
        let mut t =
            format!("d4:infod6:lengthi{length}e4:name5:a.bin12:piece lengthi{piece}e").into_bytes();
        t.extend(format!("6:pieces{hashes}:").bytes());
        t.extend(std::iter::repeat_n(0u8, hashes));
        t.extend(b"ee");
        t
    }

    /// A piece length of 0 or too large, more pieces or blocks than librqbit counts, or not one
    /// hash per piece: refused before librqbit reads the torrent, by every call that takes one,
    /// with the same error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn torrents_whose_pieces_dont_add_up_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        let out = tmp.path().join("out");
        let multi = |piece: u64, lens: &[u64]| {
            let mut t = b"d4:infod5:filesl".to_vec();
            for (i, len) in lens.iter().enumerate() {
                t.extend(format!("d6:lengthi{len}e4:pathl5:{i}.binee").bytes());
            }
            t.extend(format!("e4:name3:set12:piece lengthi{piece}e6:pieces20:").bytes());
            t.extend([0u8; 20]);
            t.extend(b"ee");
            t
        };
        let bad = [
            // Piece length 0.
            torrent_with_pieces(5, 0, 20),
            // Larger than any torrent's pieces.
            torrent_with_pieces(5, 1 << 30, 20),
            torrent_with_pieces(5, u64::from(u32::MAX), 20),
            // More pieces than librqbit counts (u32), hashes or not.
            torrent_with_pieces(1 << 40, 1, 20),
            // More 16 KiB blocks than it counts.
            torrent_with_pieces(1 << 47, 512 << 20, 20 * (1 << 18)),
            // 1 piece, and no hash for it, or part of one; 2 pieces and a hash for one.
            torrent_with_pieces(5, 16384, 0),
            torrent_with_pieces(5, 16384, 19),
            torrent_with_pieces(16385, 16384, 20),
            // More hashes than pieces: one more (whole or in part), or many.
            torrent_with_pieces(16384, 16384, 40),
            torrent_with_pieces(5, 16384, 21),
            torrent_with_pieces(5, 1, 120),
            // Sizes that add past what a u64 holds.
            multi(16384, &[u64::MAX, 2]),
        ];
        for bytes in &bad {
            let what = String::from_utf8_lossy(&bytes[..bytes.len().min(90)]).into_owned();
            assert!(
                matches!(files_from_bytes(bytes), Err(TorrentError::BadPieces)),
                "{what}"
            );
            assert_eq!(magnet_link(bytes), None, "{what}");
            assert_eq!(file_done_from_map(bytes, &[0xff; 64]), None, "{what}");
            let listed = t
                .metadata(&Source::File(bytes.clone()), Duration::from_secs(5), None)
                .await;
            assert!(
                matches!(listed, Err(TorrentError::BadPieces)),
                "{what}: {listed:?}"
            );
            let added = t.add(bytes, &out, None, Vec::new(), false).await;
            assert!(
                matches!(added, Err(TorrentError::BadPieces)),
                "{what}: {added:?}"
            );
        }
        assert_eq!(
            TorrentError::BadPieces.to_string(),
            "this .torrent file is damaged: its pieces don't match its files"
        );
        assert!(!out.exists(), "nothing was written");
        // Their neighbours that add up still list: the smallest and largest pieces, one piece
        // or many, a last piece shorter or whole.
        for good in [
            torrent_with_pieces(5, 1, 100),
            torrent_with_pieces(5, 16384, 20),
            torrent_with_pieces(16384, 16384, 20),
            torrent_with_pieces(16385, 16384, 40),
            torrent_with_pieces(32768, 16384, 40),
            torrent_with_pieces(5, 512 << 20, 20),
            multi(16384, &[3, 2]),
        ] {
            let what = String::from_utf8_lossy(&good[..good.len().min(90)]).into_owned();
            assert!(files_from_bytes(&good).is_ok(), "{what}");
            assert!(magnet_link(&good).is_some(), "{what}");
            let listed = t
                .metadata(&Source::File(good.clone()), Duration::from_secs(5), None)
                .await;
            assert!(listed.is_ok(), "{what}: {listed:?}");
        }
        t.stop().await;
    }

    /// A magnet link with a file range of a hundred billion files (`so=`): the range is left
    /// out and the lookup goes on as any other (here, with no DHT or tracker to ask, it says
    /// so at once).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_magnet_s_file_range_never_reaches_the_engine() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        for so in [
            "0-99999999999",
            "0-18446744073709551615",
            "5,0-99999999999,7",
        ] {
            let magnet = format!(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=x&so={so}"
            );
            let looked = t
                .metadata(&Source::Magnet(magnet), Duration::from_secs(1), None)
                .await;
            assert!(
                matches!(looked, Err(TorrentError::Engine(ref why)) if why.contains("no known way")),
                "{so}: {looked:?}"
            );
        }
        t.stop().await;
    }

    /// The session's tracker client is MDM's (`tracker_http`): an HTTP tracker's redirect within
    /// the same address is followed and says nothing of where it came from (no `Referer`). That
    /// the client refuses a redirect elsewhere, and names that lead to this computer, is tested
    /// in `tracker_http`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_session_asks_trackers_through_mdm_s_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![1u8; 20_000]).unwrap();
        let torrent = make_torrent(&src).await;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&req).to_ascii_lowercase();
                    let answer = if req.starts_with("get /announce") {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/again\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        let body = "d8:intervali600e5:peers0:e";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    // Recorded before it is answered: the request its redirect leads to can't
                    // be recorded first, however late this task runs after its answer.
                    let _ = tx.send(req);
                    let _ = s.write_all(answer.as_bytes()).await;
                });
            }
        });
        let t = Torrents::start(Config {
            upnp: false,
            lsd: false,
            dht: false,
            listen_ip: Some(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)),
            require_authorization: false,
            ..Config::new(tmp.path().join("s"))
        })
        .await
        .unwrap();
        // The tracker on loopback, given straight to librqbit (MDM's own adds drop it).
        t.session
            .add_torrent(
                AddTorrent::from_bytes(torrent),
                Some(AddTorrentOptions {
                    output_folder: Some(tmp.path().join("got").to_string_lossy().into_owned()),
                    overwrite: true,
                    paused: false,
                    trackers: Some(vec![format!("http://127.0.0.1:{port}/announce")]),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let wait = Duration::from_secs(20);
        let first = tokio::time::timeout(wait, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.starts_with("get /announce?"), "{first}");
        let again = tokio::time::timeout(wait, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(again.starts_with("get /again"), "{again}");
        assert!(!again.contains("\r\nreferer:"), "{again}");
        t.stop().await;
    }

    /// #40: the torrents librqbit saved go through the name check when the session starts again;
    /// one saved without its .torrent is taken out too (the app adds it again from its own copy).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saved_torrents_are_checked_at_start() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let out = tmp.path().join("out");
        let t = Torrents::start(offline(&state)).await.unwrap();
        let good = t
            .add(&torrent_naming("fine.bin"), &out, None, Vec::new(), true)
            .await
            .unwrap();
        t.stop().await;

        // Beside it, as librqbit saves them: an unsafe torrent, and one without its .torrent.
        let dir = state.join("session");
        let db = dir.join("session.json");
        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&db).unwrap()).unwrap();
        let saved = doc["torrents"].as_object_mut().unwrap();
        let entry = saved.values().next().unwrap().clone();
        assert_eq!(entry["info_hash"], good.as_str(), "librqbit's format");
        // Names librqbit itself would write (inside `out`), so the check is what refuses them: a
        // file `a` and a folder `a` (for `a/b`), which no disk holds. (A name a disk can't hold
        // as it is is made plain by the engine since #2077, not refused.)
        let mut bad = b"d4:infod5:filesl".to_vec();
        bad.extend(b"d6:lengthi5e4:pathl1:aeed6:lengthi5e4:pathl1:a1:beee");
        bad.extend(b"4:name4:test12:piece lengthi16384e6:pieces20:");
        bad.extend([0u8; 20]);
        bad.extend(b"ee");
        let bad_hash = librqbit::torrent_from_bytes(&bad)
            .unwrap()
            .info_hash
            .as_string();
        std::fs::write(dir.join(format!("{bad_hash}.torrent")), &bad).unwrap();
        let lost = "ab".repeat(20);
        for (n, hash) in [(1000, &bad_hash), (1001, &lost)] {
            let mut e = entry.clone();
            e["info_hash"] = hash.as_str().into();
            saved.insert(n.to_string(), e);
        }
        std::fs::write(&db, serde_json::to_string(&doc).unwrap()).unwrap();

        // A magnet can't resolve offline: without the check this start would wait for ever.
        let t = tokio::time::timeout(Duration::from_secs(30), Torrents::start(offline(&state)))
            .await
            .expect("the session started")
            .unwrap();
        assert!(t.has(&good), "the safe one is kept");
        assert!(!t.has(&bad_hash), "the unsafe one is taken out");
        assert!(!t.has(&lost), "the one without its .torrent is taken out");
        assert!(!dir.join(format!("{bad_hash}.torrent")).exists());
        t.stop().await;
    }

    /// #1357: a saved list librqbit can't read (empty after a crash or a power cut, or garbage)
    /// no longer stops every session from starting: it is kept beside, as
    /// `session.json.broken-<seconds>`, and the session starts with a new one. The torrent,
    /// added again from its .torrent as the app does, finds its pieces on disk; the new list is
    /// saved and read back at the next start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broken_saved_list_is_set_aside() {
        async fn finished(t: &Torrents, hash: &str, what: &str) {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let s = t.stats(hash).unwrap();
                if s.phase == Phase::Finished && s.done == s.total {
                    return;
                }
                assert!(std::time::Instant::now() < deadline, "{what}: {s:?}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        // RUST_LOG=mdm_torrent=warn shows the warning (the PR's log excerpt).
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let mut garbage = b"{\"torrents\":{\"0\":{\"info_hash\":\"ab".to_vec();
        garbage.extend([0u8; 64]);
        for (what, broken) in [
            ("empty", Vec::new()),
            ("garbage", garbage),
            ("no list", b"{}".to_vec()),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let state = tmp.path().join("state");
            let data = tmp.path().join("data").join("set");
            std::fs::create_dir_all(&data).unwrap();
            let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 241) as u8).collect();
            std::fs::write(data.join("a.bin"), &bytes).unwrap();
            let torrent = make_torrent(&data).await;

            let t = Torrents::start(offline(&state)).await.unwrap();
            let hash = t
                .add(&torrent, &data, None, Vec::new(), false)
                .await
                .unwrap();
            finished(&t, &hash, what).await;
            t.stop().await;
            let dir = state.join("session");
            let db = dir.join(SESSION_FILE);
            assert!(db.is_file() && dir.join(format!("{hash}.bitv")).is_file());

            std::fs::write(&db, &broken).unwrap();
            let t = Torrents::start(offline(&state))
                .await
                .unwrap_or_else(|e| panic!("{what}: the session starts: {e}"));
            assert!(!t.has(&hash), "{what}: a new list, without it");
            let aside: Vec<PathBuf> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("session.json.broken-"))
                })
                .collect();
            assert_eq!(aside.len(), 1, "{what}: kept beside: {aside:?}");
            assert_eq!(
                std::fs::read(&aside[0]).unwrap(),
                broken,
                "{what}: as it was"
            );

            // Added again as the app does: its pieces are found on disk, nothing to fetch.
            let again = t
                .add(&torrent, &data, None, Vec::new(), false)
                .await
                .unwrap();
            assert_eq!(again, hash);
            finished(&t, &hash, what).await;
            t.stop().await;
            assert_eq!(std::fs::read(data.join("a.bin")).unwrap(), bytes);

            // The new list works: the next start restores the torrent from it.
            let t = Torrents::start(offline(&state)).await.unwrap();
            assert!(t.has(&hash), "{what}: restored from the new list");
            t.stop().await;
        }
    }

    /// A file replaced through `replace_file` has the new bytes, and no temporary file is left.
    #[test]
    fn files_are_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (path, tmp) = (dir.path().join("f.json"), dir.path().join("f.json.tmp"));
        std::fs::write(&path, b"old").unwrap();
        replace_file(&path, &tmp, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!tmp.exists());
        assert!(session_list_error(b"{\"torrents\":{}}").is_none());
        for broken in [
            &b""[..],
            b"   ",
            b"\0\0\0",
            b"[]",
            b"{\"torrents\":[]}",
            b"{\"torr",
        ] {
            assert!(session_list_error(broken).is_some(), "{broken:?}");
        }
    }

    /// #40: a kept torrent keeps only the trackers MDM may contact, in session.json and in its
    /// .torrent (whose info, so its hash, stays the same); with a proxy, UDP ones go too.
    /// #40: a fixed port is the one listened on; with a proxy nothing listens (incoming
    /// connections would go around it). Nothing else of the network is on (no DHT, UPnP, LSD).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_port_and_the_proxy_are_honoured() {
        let tmp = tempfile::tempdir().unwrap();
        let free = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        // Not offline (its trackers' and listener's own settings are what is tested), but on
        // loopback: a listener on every address makes Windows Firewall ask about each new
        // test build.
        let quiet = |dir: &str| Config {
            upnp: false,
            dht: false,
            lsd: false,
            listen_ip: Some(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)),
            require_authorization: false,
            ..Config::new(tmp.path().join(dir))
        };
        let t = Torrents::start(Config {
            port: Some(free),
            ..quiet("fixed")
        })
        .await
        .unwrap();
        assert_eq!(t.listen_addr().map(|a| a.port()), Some(free));
        assert!(
            t.listen_addr().is_some_and(|a| a.ip().is_loopback()),
            "on loopback: {:?}",
            t.listen_addr()
        );
        t.stop().await;
        let t = Torrents::start(Config {
            proxy: Some("socks5://127.0.0.1:9".into()),
            ..quiet("proxied")
        })
        .await
        .unwrap();
        assert_eq!(t.listen_addr(), None, "nothing listens behind a proxy");
        t.stop().await;
    }

    /// #650: with no port in Torrent settings, the one picked is kept: the next session
    /// listens on it again, for TCP and uTP (#1384: the one before, stopped and let go of as the
    /// app does, frees its UDP socket in a moment). When another program has it by then, another
    /// one is taken, and kept from then on. A port set in Torrent settings isn't saved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_picked_port_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        // On loopback: a listener on every address makes Windows Firewall ask about each new
        // test build.
        let cfg = |dir: &str| Config {
            upnp: false,
            dht: false,
            lsd: false,
            listen_ip: Some(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)),
            require_authorization: false,
            ..Config::new(tmp.path().join(dir))
        };
        let port = |t: &Torrents| t.listen_addr().expect("listens").port();
        let saved = || saved_port(&tmp.path().join("auto"));

        let t = Torrents::start(cfg("auto")).await.unwrap();
        let first = port(&t);
        assert_eq!(saved(), Some(first));
        t.stop().await;
        drop(t);
        let t = Torrents::start(cfg("auto")).await.unwrap();
        assert_eq!(port(&t), first, "the same port again");
        assert!(
            std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, first)).is_err(),
            "uTP listens on {first} again"
        );
        t.stop().await;
        drop(t);

        let other = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, first)).unwrap();
        let t = Torrents::start(cfg("auto")).await.unwrap();
        let second = port(&t);
        assert_ne!(second, first, "another program has it");
        assert_eq!(saved(), Some(second));
        t.stop().await;
        drop(other);

        let free = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let t = Torrents::start(Config {
            port: Some(free),
            ..cfg("fixed")
        })
        .await
        .unwrap();
        assert_eq!(port(&t), free);
        assert_eq!(saved_port(&tmp.path().join("fixed")), None);
        t.stop().await;
    }

    /// #1384: a port another program has for UDP (TCP's twin free) is not listened on with TCP
    /// only, uTP left off for the session: the saved one is left for one free for both, whose
    /// UDP the session then holds. Before, CI runners' sessions met a UDP port taken now and
    /// then and never reached a peer on uTP.
    /// #1589: the port the session moves to was once picked by asking UDP for a number and
    /// probing TCP on it, and on Windows the UDP allocator's numbers can run through a range
    /// the system has taken from TCP (Hyper-V's, WSL's, which move as they start and stop) —
    /// every probe failed, and the choice fell back to this test's saved port, taken for UDP:
    /// "the port taken for UDP was kept", once in a full run. Picked from the TCP side now
    /// (`free_for_both`), and a session that still loses uTP is started again on another port
    /// (`UTP_TRIES`), so the port this test reads is one uTP really holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_port_taken_for_udp_is_left_for_one_free_for_both() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("s");
        std::fs::create_dir_all(&state).unwrap();
        let (taken, port) = loop {
            let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = udp.local_addr().unwrap().port();
            if std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
                break (udp, port);
            }
        };
        std::fs::write(state.join(PORT_FILE), port.to_string()).unwrap();
        let t = Torrents::start(offline(&state)).await.unwrap();
        let got = t.listen_addr().expect("listens").port();
        assert_ne!(got, port, "the port taken for UDP was kept");
        assert_eq!(saved_port(&state), Some(got));
        assert!(
            std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, got)).is_err(),
            "uTP listens on {got} too"
        );
        t.stop().await;
        drop(taken);
    }

    /// #1589: the port picked was free for TCP and UDP, and another program took it for UDP in
    /// the moment before librqbit bound it (here, held in that gap and kept, as the issue's
    /// script did). librqbit then listened on TCP alone, without uTP, for the whole session, and
    /// MDM's check after the start (a UDP bind there failing) took the other program's socket
    /// for uTP's. With uTP required, that start fails, and the session listens on another port,
    /// where uTP itself holds UDP.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_port_taken_for_udp_in_the_gap_is_left_for_another() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("s");
        std::fs::create_dir_all(&state).unwrap();
        let held: Arc<std::sync::Mutex<Option<std::net::UdpSocket>>> = Default::default();
        let hold = held.clone();
        super::gap::on(&state, move |port| {
            let mut held = hold.lock().unwrap();
            if held.is_none() && port != 0 {
                *held = Some(std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).unwrap());
            }
        });
        let t = Torrents::start(offline(&state)).await.unwrap();
        let taken = held
            .lock()
            .unwrap()
            .as_ref()
            .expect("a port was picked and held in the gap")
            .local_addr()
            .unwrap()
            .port();
        let got = t.listen_addr().expect("listens").port();
        assert_ne!(got, taken, "the port taken for UDP in the gap was kept");
        assert!(
            std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, got)).is_err(),
            "uTP listens on {got}"
        );
        t.stop().await;
    }

    /// #1589: the TCP probe once bound with the address reuse the socket library sets, as
    /// librqbit's own listeners do, and on Windows reuse, where both sockets set it, lets a bind
    /// take a port another of MDM's sessions is listening on. A port a parallel session held
    /// probed as free, and two sessions could take the same number, the second's uTP left off
    /// for its whole run. The probe binds without the reuse now, and refuses it. (Linux refused
    /// it either way: there the test holds as well.)
    #[tokio::test]
    async fn a_port_another_program_listens_on_is_not_free() {
        use librqbit_dualstack_sockets::{BindOpts, TcpListener};
        let l = ListenerOptions {
            mode: ListenerMode::TcpAndUtp,
            listen_addr: (std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0).into(),
            ipv4_only: true,
            ..Default::default()
        };
        // Held as a parallel session holds it: through the socket library, with the options
        // librqbit's listener gives it (the library adds the reuse to every TCP socket).
        let held = TcpListener::bind_tcp(
            (std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0).into(),
            BindOpts {
                request_dualstack: !l.ipv4_only,
                reuseport: false,
                ..BindOpts::default()
            },
        )
        .unwrap();
        let port = held.bind_addr().port();
        assert_eq!(free_for_both(&l, port, false), None);
    }

    /// #650: the DHT starts from several public routers, not librqbit's two alone; a test's
    /// own nodes replace them.
    #[test]
    fn the_dht_has_fallback_routers() {
        let cfg = Config::new(PathBuf::from("state"));
        let nodes = bootstrap_nodes(&cfg);
        for router in [
            "dht.libtorrent.org:25401",
            "dht.transmissionbt.com:6881",
            "router.bittorrent.com:6881",
            "router.utorrent.com:6881",
        ] {
            assert!(nodes.iter().any(|n| n == router), "{router} in {nodes:?}");
        }
        let own = Config {
            dht_bootstrap: Some(vec!["127.0.0.1:6881".into()]),
            ..cfg
        };
        assert_eq!(bootstrap_nodes(&own), ["127.0.0.1:6881"]);
    }

    /// A site can leave a line break after a complete .torrent (#3933). Its first dictionary
    /// is the whole torrent, even if another dictionary or arbitrary bytes follow it.
    #[test]
    fn torrent_readers_ignore_trailing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.torrent");
        let tracker = "https://tracker.example/announce";
        let mut plain = format!("d8:announce{}:{tracker}", tracker.len()).into_bytes();
        plain.extend(&torrent_with_pieces(5, 16384, 20)[1..]);
        let hash = librqbit::torrent_from_bytes(&plain).unwrap().info_hash;
        for tail in [b"\r\n".as_slice(), b"\xff\0e", b"d8:announce3:bade"] {
            let bytes = [plain.as_slice(), tail].concat();
            assert_eq!(info_hash_of(&bytes).unwrap(), hash.as_string());
            assert_eq!(
                files_from_bytes(&bytes).unwrap(),
                files_from_bytes(&plain).unwrap()
            );
            assert_eq!(file_done_from_map(&bytes, &[0x80]), Some(vec![5]));
            assert_eq!(magnet_link(&bytes), magnet_link(&plain));
            assert_eq!(
                rename_plugin::original_files(&bytes),
                [PathBuf::from("a.bin")]
            );
            assert_eq!(trackers::listed(&bytes), [tracker]);
            assert!(!trackers::private(&bytes));
            assert_eq!(trackers::filter_torrent(&bytes, false).unwrap(), plain);
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(read_file(&path).unwrap(), plain);
        }

        // Don't repair a missing terminator, skip a bad first dictionary or hide bad pieces.
        let invalid = [b"de".as_slice(), &plain].concat();
        assert!(matches!(
            info_hash_of(&invalid),
            Err(TorrentError::NotATorrent)
        ));
        let mut short = plain;
        short.pop();
        short.extend(b"\r\n");
        assert!(matches!(
            info_hash_of(&short),
            Err(TorrentError::NotATorrent)
        ));
        assert!(trackers::filter_torrent(&short, false).is_none());
        let mut bad = torrent_with_pieces(5, 0, 20);
        bad.extend(b"\r\n");
        assert!(matches!(info_hash_of(&bad), Err(TorrentError::BadPieces)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_torrent_with_trailing_data_lists_and_adds_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        let plain = torrent_with_pieces(5, 16384, 20);
        let mut bytes = plain.clone();
        bytes.extend(b"\r\n");
        let meta = t
            .metadata(&Source::File(bytes.clone()), Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(meta.torrent, plain);
        let hash = t
            .add(&bytes, &tmp.path().join("out"), None, Vec::new(), true)
            .await
            .unwrap();
        assert_eq!(hash, meta.info_hash);
        t.stop().await;
    }

    #[test]
    fn torrent_files_are_read_up_to_their_cap() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.torrent");
        std::fs::write(&small, torrent_naming("a.bin")).unwrap();
        assert_eq!(read_file(&small).unwrap(), torrent_naming("a.bin"));
        let big = dir.path().join("big.torrent");
        std::fs::write(&big, vec![b'x'; MAX_TORRENT_FILE as usize + 1]).unwrap();
        assert_eq!(
            read_file(&big).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(read_file(&dir.path().join("none.torrent")).is_err());
    }

    #[test]
    fn kept_torrents_lose_the_trackers_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let plain = torrent_naming("fine.bin");
        let hash = librqbit::torrent_from_bytes(&plain)
            .unwrap()
            .info_hash
            .as_string();
        let local = "http://127.0.0.1:9/announce";
        let mut with_tracker = format!("d8:announce{}:{local}", local.len()).into_bytes();
        with_tracker.extend(&plain[1..]);
        assert_eq!(
            librqbit::torrent_from_bytes(&with_tracker)
                .unwrap()
                .info_hash
                .as_string(),
            hash
        );
        std::fs::write(dir.path().join(format!("{hash}.torrent")), &with_tracker).unwrap();
        let doc = serde_json::json!({ "torrents": { "0": {
            "info_hash": hash,
            "trackers": ["udp://t.example:1337/a", local, "https://t.example/a"],
            "output_folder": "x", "only_files": null, "is_paused": true,
        }}});
        std::fs::write(dir.path().join("session.json"), doc.to_string()).unwrap();
        prepare_saved(dir.path(), true);
        let back: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("session.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            back["torrents"]["0"]["trackers"],
            serde_json::json!(["https://t.example/a"])
        );
        let rewritten = std::fs::read(dir.path().join(format!("{hash}.torrent"))).unwrap();
        assert_eq!(
            rewritten, plain,
            "the announce key is gone, the rest byte for byte"
        );
        assert!(check_bytes(&rewritten).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn seed_to_a_second_session_with_only_the_chosen_file() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..120_000u32).map(|i| (i % 13) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let torrent = make_torrent(&src).await;

        // The seeder: its files are already there.
        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        assert_eq!(meta.name, "set");
        assert_eq!(meta.total(), 420_000);
        let names: Vec<String> = meta
            .files
            .iter()
            .map(|f| f.path.to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.ends_with("a.bin")), "{names:?}");
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        assert_eq!(hash, meta.info_hash);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(seeder.pieces(&hash).iter().all(|p| *p));
        let addr = seeder.listen_addr().expect("seeder listens");

        // The leecher wants only b.bin.
        let only_b = meta
            .files
            .iter()
            .position(|f| f.path.ends_with("b.bin"))
            .unwrap();
        let leecher = Torrents::start(offline(&tmp.path().join("s2")))
            .await
            .unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        assert!(out.ends_with("set"), "several files: their own folder");
        let h2 = leecher
            .add(&torrent, &out, Some(vec![only_b]), vec![addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = leecher.stats(&h2).unwrap();
            if s.phase == Phase::Finished {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no transfer: {s:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let got = std::fs::read(out.join(&meta.files[only_b].path)).unwrap();
        assert_eq!(got, b);
        assert!(
            leecher.trackers(&h2).is_empty(),
            "a torrent without trackers"
        );

        leecher.pause(&h2).await.unwrap();
        assert_eq!(leecher.stats(&h2).unwrap().phase, Phase::Paused);
        leecher.remove(&h2, false).await.unwrap();
        assert!(!leecher.has(&h2));
        assert!(
            out.join(&meta.files[only_b].path).exists(),
            "files stay unless asked"
        );
        seeder.stop().await;
        leecher.stop().await;
    }

    /// A torrent made from a folder lists its files by name, not in the order the file system
    /// keeps them (hashed on ext4, newest first on tmpfs, case-insensitive on NTFS): the same
    /// files make the same torrent everywhere, and which files share a piece doesn't change
    /// from one computer to the next.
    #[tokio::test]
    async fn a_torrent_made_from_a_folder_lists_its_files_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let mut hashes = Vec::new();
        for (n, order) in [
            ["c.txt", "b.bin", "a.bin", "Z.bin"],
            ["a.bin", "Z.bin", "c.txt", "b.bin"],
        ]
        .into_iter()
        .enumerate()
        {
            let src = tmp.path().join(n.to_string()).join("set");
            std::fs::create_dir_all(&src).unwrap();
            for name in order {
                std::fs::write(src.join(name), vec![name.as_bytes()[0]; 20_000]).unwrap();
            }
            let torrent = make_torrent(&src).await;
            let parsed = librqbit::torrent_from_bytes(&torrent).unwrap();
            let names: Vec<String> = parsed
                .info
                .data
                .files
                .as_ref()
                .unwrap()
                .iter()
                .map(|f| String::from_utf8_lossy(f.path[0].as_ref()).into_owned())
                .collect();
            assert_eq!(names, ["Z.bin", "a.bin", "b.bin", "c.txt"]);
            hashes.push(parsed.info_hash);
        }
        assert_eq!(hashes[0], hashes[1], "the same files, the same torrent");
    }

    /// Unticked files are not made in the download's folder: the pieces they share with the
    /// ticked one are kept in a parts file, and a file ticked later gets its bytes from there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unticked_files_stay_out_of_the_folder_until_ticked() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..300_001u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..120_003u32).map(|i| (i % 13) as u8).collect();
        let c: Vec<u8> = b"a small file that shares the last piece of b.bin".to_vec();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        std::fs::write(src.join("c.txt"), &c).unwrap();
        let torrent = make_torrent(&src).await;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().expect("seeder listens");
        let index = |name: &str| meta.files.iter().position(|f| f.path.ends_with(name));
        let (ia, ib, ic) = (
            index("a.bin").unwrap(),
            index("b.bin").unwrap(),
            index("c.txt").unwrap(),
        );
        assert!(
            ia < ib && ib < ic,
            "listed by name, so c.txt shares b.bin's last piece"
        );

        // The leecher, as the app runs it: only the files MDM hands over are opened.
        let mut config = offline(&tmp.path().join("s2"));
        config.require_authorization = true;
        let session = config.state_dir.join("session");
        let leecher = Torrents::start(config).await.unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        let make = |i: usize| {
            let path = out.join(&meta.files[i].path);
            authorized_storage::PreparedFile {
                index: i,
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .unwrap(),
                path,
            }
        };
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ib)],
                parted: vec![ia, ic],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let h2 = leecher
            .add(&torrent, &out, Some(vec![ib]), vec![addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = leecher.stats(&h2).unwrap();
            if s.phase == Phase::Finished {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no transfer: {s:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(std::fs::read(out.join(&meta.files[ib].path)).unwrap(), b);
        let mut there: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        there.sort();
        assert_eq!(there, ["b.bin"], "only the ticked file is in the folder");
        let parts = session.join(format!("{h2}.parts"));
        assert!(parts.join(ia.to_string()).is_file(), "a.bin's shared piece");
        assert!(parts.join(ic.to_string()).is_file(), "c.txt's shared piece");
        assert!(authorized_storage::is_parted(&session, &h2, ic));

        // c.txt ticked: made now, the torrent opened again on it, its bytes from the parts.
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ib), make(ic)],
                parted: vec![ia],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        leecher
            .choose(&h2, &[ib, ic].into_iter().collect())
            .await
            .unwrap();
        leecher.readd(&h2, &torrent, false).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = leecher.stats(&h2).unwrap();
            if s.phase == Phase::Finished {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "not finished: {s:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(std::fs::read(out.join(&meta.files[ic].path)).unwrap(), c);
        assert!(!parts.join(ic.to_string()).exists(), "moved into c.txt");
        assert!(!out.join(&meta.files[ia].path).exists());
        assert!(!authorized_storage::is_parted(&session, &h2, ic));

        leecher.remove(&h2, false).await.unwrap();
        authorized_storage::remove_parts(&session, &h2).unwrap();
        assert!(!parts.exists());
        authorized_storage::forget(&session, &h2);
        seeder.stop().await;
        leecher.stop().await;
    }

    /// A torrent of 2,000 small files (up to 1000 bytes), all ticked, handed over as the app does (a few open, the
    /// others checked and closed, given again one by one by `open_one`), in a session whose
    /// budget is 24 open files: never more than 24 open (Linux: the process's descriptors into
    /// the folder agree), nothing open while it is paused, and every file whole at the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_of_many_files_keeps_few_open() {
        const MAX: usize = 24;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        let files: Vec<(PathBuf, Vec<u8>)> = (0..2000usize)
            .map(|i| {
                (
                    PathBuf::from(format!("d{:02}", i % 40)).join(format!("f{i:04}.bin")),
                    (0..1 + (i * 37) % 1000).map(|j| (i + j) as u8).collect(),
                )
            })
            .collect();
        for (p, b) in &files {
            let p = src.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b).unwrap();
        }
        let torrent = make_torrent(&src).await;
        let mut seeding = offline(&tmp.path().join("s1"));
        seeding.open_files = Some(MAX);
        let seeder = Torrents::start(seeding).await.unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        wait_for(&seeder, &hash, "checked", 60, |s| {
            s.phase == Phase::Finished
        })
        .await;
        assert!(seeder.open_files() <= MAX, "{}", seeder.open_files());
        // About 1 MB at 128 KiB/s, some 8 s: paused a third of the way, well before the end
        // even if the limit lets a second's worth through at once.
        seeder.set_upload_limit(Some(128 * 1024));
        let addr = seeder.listen_addr().expect("seeder listens");

        let mut config = offline(&tmp.path().join("s2"));
        config.require_authorization = true;
        config.open_files = Some(MAX);
        let session = config.state_dir.join("session");
        let leecher = Torrents::start(config).await.unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        // As `prepare_for`: every ticked file made, the first few handed over open.
        let mut prepared = authorized_storage::Prepared::default();
        for (index, f) in meta.files.iter().enumerate() {
            let path = out.join(&f.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            if index < 8 {
                prepared
                    .files
                    .push(authorized_storage::PreparedFile { index, path, file });
            } else {
                prepared.later.push(authorized_storage::LaterFile {
                    index,
                    path,
                    identity: [0; 5],
                });
            }
        }
        let (out2, meta2) = (out.clone(), meta.clone());
        let given = Arc::new(AtomicUsize::new(0));
        let given2 = given.clone();
        // Linux: the descriptors into the folder each time the app is asked for a file, before
        // it opens it. Room is made in the budget first, so there is always one free for it.
        let before_open = Arc::new(AtomicUsize::new(0));
        let before_open2 = before_open.clone();
        let open_one: authorized_storage::OpenOne = Arc::new(move |index| {
            // Opened again where it is, never made.
            given2.fetch_add(1, Ordering::Relaxed);
            before_open2.fetch_max(fds_under(&out2).unwrap_or(0), Ordering::Relaxed);
            let path = out2.join(&meta2.files[index].path);
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)?;
            Ok(authorized_storage::PreparedFile { index, path, file })
        });
        authorized_storage::authorize_lazily(
            &session,
            &meta.info_hash,
            &out,
            prepared,
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
            open_one,
        );
        let h2 = leecher
            .add(&torrent, &out, None, vec![addr], false)
            .await
            .unwrap();
        let (mut most, mut most_fds) = (0, 0);
        let sample = |most: &mut usize, most_fds: &mut usize| {
            *most = (*most).max(leecher.open_files());
            *most_fds = (*most_fds).max(fds_under(&out).unwrap_or(0));
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            sample(&mut most, &mut most_fds);
            let s = leecher.stats(&h2).unwrap();
            if s.done * 3 >= s.total && s.phase == Phase::Downloading {
                break;
            }
            assert!(
                s.phase != Phase::Finished,
                "finished before the pause: {s:?}"
            );
            assert!(std::time::Instant::now() < deadline, "no transfer: {s:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        leecher.pause(&h2).await.unwrap();
        assert_eq!(leecher.open_files(), 0, "a paused torrent holds no file");
        assert_eq!(fds_under(&out).unwrap_or(0), 0);

        // Started again with no new grant (a Start that found nothing changed): each file is
        // given again when it is first used.
        leecher.resume(&h2).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            sample(&mut most, &mut most_fds);
            let s = leecher.stats(&h2).unwrap();
            if s.phase == Phase::Finished {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "not finished: {s:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(most > 0 && most <= MAX, "at most {MAX} open, saw {most}");
        assert!(most_fds <= MAX, "descriptors into the folder: {most_fds}");
        let before_open = before_open.load(Ordering::Relaxed);
        assert!(
            before_open < MAX,
            "a file was opened with no room made for it: {before_open} open before"
        );
        assert!(
            given.load(Ordering::Relaxed) >= files.len() - 8,
            "every file handed over closed was given again"
        );
        for (p, b) in &files {
            assert_eq!(&std::fs::read(out.join(p)).unwrap(), b, "{p:?}");
        }
        leecher.remove(&h2, false).await.unwrap();
        authorized_storage::forget(&session, &h2);
        seeder.stop().await;
        leecher.stop().await;
    }

    /// Linux: how many of the process's descriptors are files under `dir`. Only those in two
    /// listings of `/proc/self/fd` in a row: one listing isn't taken at one instant, and counts
    /// a file closed and another opened while it is read.
    fn fds_under(dir: &Path) -> Option<usize> {
        #[cfg(target_os = "linux")]
        {
            let dir = std::fs::canonicalize(dir).ok()?;
            let listing = || -> Option<std::collections::HashSet<(std::ffi::OsString, std::path::PathBuf)>> {
                Some(
                    std::fs::read_dir("/proc/self/fd")
                        .ok()?
                        .filter_map(|e| {
                            let e = e.ok()?;
                            let to = std::fs::read_link(e.path()).ok()?;
                            to.starts_with(&dir).then(|| (e.file_name(), to))
                        })
                        .collect(),
                )
            };
            let first = listing()?;
            let second = listing()?;
            Some(first.intersection(&second).count())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = dir;
            None
        }
    }

    /// Ticking and unticking while it downloads (the app's Files tab: the ticked file is made,
    /// the torrent opened again on it, its pieces and peers kept): the ticked file comes whole,
    /// the unticked one, ours already, stays in the folder, and it finishes without the rest of
    /// that one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ticking_and_unticking_while_it_downloads() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..300_001u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..400_003u32).map(|i| (i % 13) as u8).collect();
        let c: Vec<u8> = b"a small file between b.bin and d.bin, ticked later".to_vec();
        let d: Vec<u8> = (0..300_007u32).map(|i| (i % 7) as u8).collect();
        for (name, bytes) in [("a.bin", &a), ("b.bin", &b), ("c.txt", &c), ("d.bin", &d)] {
            std::fs::write(src.join(name), bytes).unwrap();
        }
        let torrent = make_torrent(&src).await;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().expect("seeder listens");
        let index = |name: &str| meta.files.iter().position(|f| f.path.ends_with(name));
        let (ia, ib, ic, id) = (
            index("a.bin").unwrap(),
            index("b.bin").unwrap(),
            index("c.txt").unwrap(),
            index("d.bin").unwrap(),
        );

        let mut config = offline(&tmp.path().join("s2"));
        config.require_authorization = true;
        let session = config.state_dir.join("session");
        let leecher = Torrents::start(config).await.unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        let make = |i: usize| {
            let path = out.join(&meta.files[i].path);
            authorized_storage::PreparedFile {
                index: i,
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .unwrap(),
                path,
            }
        };
        let no_reopen =
            || -> Arc<dyn Fn() -> std::io::Result<authorized_storage::Prepared> + Send + Sync> {
                Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into()))
            };

        // b.bin and d.bin ticked, slowly enough to change the choice halfway.
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ib), make(id)],
                parted: vec![ia, ic],
                ..Default::default()
            },
            no_reopen(),
        );
        // The session's limit, there before the first piece is asked for.
        leecher.set_download_limit(Some(64 * 1024));
        let h2 = leecher
            .add(&torrent, &out, Some(vec![ib, id]), vec![addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = leecher.stats(&h2).unwrap();
            assert_ne!(s.phase, Phase::Finished, "never seen halfway: {s:?}");
            if s.phase == Phase::Downloading && s.fetched > 0 {
                assert!(s.done < s.total, "not halfway: {s:?}");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no transfer: {s:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!out.join(&meta.files[ic].path).exists());

        // Halfway: c.txt ticked, d.bin unticked, as the Files tab does it.
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ib), make(ic), make(id)],
                parted: vec![ia],
                ..Default::default()
            },
            no_reopen(),
        );
        leecher
            .choose(&h2, &[ib, ic].into_iter().collect())
            .await
            .unwrap();
        leecher.readd(&h2, &torrent, false).await.unwrap();
        leecher.set_download_limit(None);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = leecher.stats(&h2).unwrap();
            if s.phase == Phase::Finished {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "not finished: {s:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(std::fs::read(out.join(&meta.files[ib].path)).unwrap(), b);
        assert_eq!(std::fs::read(out.join(&meta.files[ic].path)).unwrap(), c);
        assert!(
            out.join(&meta.files[id].path).is_file(),
            "an unticked file of ours stays"
        );
        assert!(!out.join(&meta.files[ia].path).exists());
        assert!(!authorized_storage::has_parts(&session, &h2, ic));

        leecher.remove(&h2, false).await.unwrap();
        authorized_storage::remove_parts(&session, &h2).unwrap();
        authorized_storage::forget(&session, &h2);
        seeder.stop().await;
        leecher.stop().await;
    }

    /// #2247: a file unticked while it downloads gets nothing more written to it but the parts
    /// of the pieces it shares with a ticked neighbour (its first and its last): the pieces in
    /// flight for it at the untick are dropped, their chunks let go. Before, the piece being
    /// fetched for it (here a whole one in its middle, slowed to 64 KiB/s) still went in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_unticked_while_it_downloads_gets_no_more_of_its_own_pieces() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..300_001u32).map(|i| (i % 251) as u8 | 1).collect();
        let b: Vec<u8> = (0..400_003u32).map(|i| (i % 13) as u8 + 1).collect();
        let c: Vec<u8> = (0..300_007u32).map(|i| (i % 7) as u8 + 1).collect();
        for (name, bytes) in [("a.bin", &a), ("b.bin", &b), ("c.bin", &c)] {
            std::fs::write(src.join(name), bytes).unwrap();
        }
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().unwrap();
        let index = |name: &str| {
            meta.files
                .iter()
                .position(|f| f.path.ends_with(name))
                .unwrap()
        };
        let (ia, ib, ic) = (index("a.bin"), index("b.bin"), index("c.bin"));
        let mut offsets = Vec::new();
        let mut at = 0u64;
        for f in &meta.files {
            offsets.push(at);
            at += f.size;
        }
        let mut config = offline(&tmp.path().join("s2"));
        config.require_authorization = true;
        let session = config.state_dir.join("session");
        let leecher = Torrents::start(config).await.unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        let make = |i: usize| {
            let path = out.join(&meta.files[i].path);
            authorized_storage::PreparedFile {
                index: i,
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .unwrap(),
                path,
            }
        };
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ia), make(ib), make(ic)],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        // Slow enough that a piece of b.bin is in flight when it is unticked.
        leecher.set_download_limit(Some(64 * 1024));
        let h2 = leecher
            .add(&torrent, &out, Some(vec![ia, ib, ic]), vec![addr], false)
            .await
            .unwrap();
        let bpath = out.join(&meta.files[ib].path);
        // Unticked a little into b.bin (a.bin has 300 001 bytes).
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let s = leecher.stats(&h2).unwrap();
            // Downloading: while it checks the files it was given, `done` counts that check.
            if s.phase == Phase::Downloading && s.done >= 400_000 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{s:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        leecher
            .choose(&h2, &[ia, ic].into_iter().collect())
            .await
            .unwrap();
        let before = std::fs::read(&bpath).unwrap();
        leecher.set_download_limit(None);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while leecher.stats(&h2).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // c.bin is whole: the ticked files lost nothing.
        assert_eq!(std::fs::read(out.join(&meta.files[ic].path)).unwrap(), c);
        let after = std::fs::read(&bpath).unwrap();
        let piece = 16 * 1024u64;
        let base = offsets[ib];
        let mut changed = std::collections::BTreeSet::new();
        for (i, (x, y)) in before
            .iter()
            .chain(std::iter::repeat(&0u8))
            .zip(after.iter())
            .enumerate()
        {
            if x != y {
                changed.insert((base + i as u64) / piece);
            }
        }
        // Only b.bin's first and last pieces are shared (with a.bin and c.bin).
        let (first, last) = (base / piece, (base + b.len() as u64 - 1) / piece);
        assert!(!base.is_multiple_of(piece) && !(base + b.len() as u64).is_multiple_of(piece));
        assert!(
            changed.iter().all(|p| *p == first || *p == last),
            "pieces of b.bin written after its untick: {changed:?} (shared: {first}, {last})"
        );
        leecher.remove(&h2, false).await.unwrap();
        authorized_storage::forget(&session, &h2);
        seeder.stop().await;
        leecher.stop().await;
    }

    /// #1623: added again while it downloads (a file ticked), it keeps every piece it had, not
    /// only those of librqbit's last saved piece map (written every 16 MiB, so here never):
    /// none is fetched twice, and the file comes whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn readd_while_it_downloads_keeps_every_piece() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..1_000_003u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..200_001u32).map(|i| (i % 13) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let torrent = make_torrent(&src).await;
        let total = (a.len() + b.len()) as u64;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().expect("seeder listens");

        let leecher = Torrents::start(offline(&tmp.path().join("s2")))
            .await
            .unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        leecher.set_download_limit(Some(64 * 1024));
        let h2 = leecher
            .add(&torrent, &out, None, vec![addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let before = loop {
            let s = leecher.stats(&h2).unwrap();
            assert_eq!(s.total, total);
            assert_ne!(s.phase, Phase::Finished, "never seen halfway: {s:?}");
            if s.phase == Phase::Downloading && s.done >= total / 4 {
                break s.done;
            }
            assert!(std::time::Instant::now() < deadline, "too slow: {s:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        leecher.readd(&h2, &torrent, false).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let after = loop {
            let s = leecher.stats(&h2).unwrap();
            if matches!(s.phase, Phase::Downloading | Phase::Finished) {
                break s;
            }
            assert!(std::time::Instant::now() < deadline, "never resumed: {s:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            after.done >= before,
            "pieces lost by the re-add: {before} before, {after:?}"
        );

        leecher.set_download_limit(None);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let end = loop {
            let s = leecher.stats(&h2).unwrap();
            if s.phase == Phase::Finished {
                break s;
            }
            assert!(std::time::Instant::now() < deadline, "not finished: {s:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Since the re-add, only what was missing then came (and a few pieces asked twice
        // near the end, at most).
        assert!(
            end.fetched <= total - before + 8 * 16 * 1024,
            "fetched again: {} before, {end:?}",
            before
        );
        for (name, bytes) in [("a.bin", &a), ("b.bin", &b)] {
            let file = meta.files.iter().find(|f| f.path.ends_with(name)).unwrap();
            assert_eq!(&std::fs::read(out.join(&file.path)).unwrap(), bytes);
        }

        seeder.stop().await;
        leecher.stop().await;
    }

    /// #2738: a folder inside a torrent renamed while it downloads (taken out for a moment,
    /// renamed on disk, put back) keeps every piece it had, goes on at the new paths, lists its
    /// files there, and is checked there after a restart; nothing is left at the old ones.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_folder_renamed_while_it_downloads_goes_on_under_its_new_name() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(src.join("Season 1")).unwrap();
        let x: Vec<u8> = (0..700_001u32).map(|i| (i % 251) as u8).collect();
        let y: Vec<u8> = (0..300_007u32).map(|i| (i % 17) as u8).collect();
        let z: Vec<u8> = (0..200_003u32).map(|i| (i % 13) as u8).collect();
        std::fs::write(src.join("Season 1").join("e01.bin"), &x).unwrap();
        std::fs::write(src.join("Season 1").join("e02.bin"), &y).unwrap();
        std::fs::write(src.join("notes.bin"), &z).unwrap();
        let torrent = make_torrent(&src).await;
        let total = (x.len() + y.len() + z.len()) as u64;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        until("the seeder checked", 20, || {
            seeder.stats(&hash).unwrap().phase == Phase::Finished
        })
        .await;
        let addr = seeder.listen_addr().expect("seeder listens");

        let state = tmp.path().join("s2");
        let session_dir = state.join("session");
        let leecher = Torrents::start(offline(&state)).await.unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        leecher.set_download_limit(Some(64 * 1024));
        leecher
            .add(&torrent, &out, None, vec![addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let before = loop {
            let s = leecher.stats(&hash).unwrap();
            assert_ne!(s.phase, Phase::Finished, "never seen halfway: {s:?}");
            if s.phase == Phase::Downloading && s.done >= total / 4 {
                break s.done;
            }
            assert!(std::time::Instant::now() < deadline, "too slow: {s:?}");
            // sleep-ok: a pause between polls, under the deadline above
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        let (files, _, _) = leecher.files(&hash).unwrap();
        let e01 = files
            .iter()
            .position(|f| f.path.ends_with("e01.bin"))
            .unwrap();
        let plan = rename_plugin::plan(&files, e01, 0, "Season One").unwrap();
        assert_eq!(plan.moved.len(), 2, "both files of the folder move");
        let original: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();

        let detached = leecher.detach_for_a_moment(&hash).await.unwrap();
        // Meanwhile what the window reads is it as it was: never gone, never fewer bytes.
        until("it read as it was while out", 5, || {
            leecher
                .seen(&hash)
                .is_some_and(|s| s.phase == Phase::Checking && s.done >= before)
        })
        .await;
        std::fs::rename(out.join(&plan.from), out.join(&plan.to)).unwrap();
        rename_plugin::set_renamed_files(&session_dir, &hash, &plan.moved, &original).unwrap();
        leecher
            .attach(&hash, &torrent, &out, None, detached)
            .await
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let after = loop {
            let s = leecher.stats(&hash).unwrap();
            if matches!(s.phase, Phase::Downloading | Phase::Finished) {
                break s;
            }
            assert!(std::time::Instant::now() < deadline, "never resumed: {s:?}");
            // sleep-ok: a pause between polls, under the deadline above
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            after.done >= before,
            "pieces lost by the rename: {before} before, {after:?}"
        );
        leecher.set_download_limit(None);
        until("it finished after the rename", 30, || {
            leecher.stats(&hash).unwrap().phase == Phase::Finished
        })
        .await;
        let end = leecher.stats(&hash).unwrap();
        assert!(
            end.fetched <= total - before + 8 * 16 * 1024,
            "fetched again: {before} before, {end:?}"
        );
        let season = out.join("Season One");
        assert_eq!(std::fs::read(season.join("e01.bin")).unwrap(), x);
        assert_eq!(std::fs::read(season.join("e02.bin")).unwrap(), y);
        assert_eq!(std::fs::read(out.join("notes.bin")).unwrap(), z);
        assert!(!out.join("Season 1").exists(), "nothing at the old name");
        let (listed, _, _) = leecher.files(&hash).unwrap();
        assert_eq!(
            listed[e01].path,
            PathBuf::from("Season One").join("e01.bin")
        );
        leecher.stop().await;

        // A restart with nothing in memory reads the renames back and checks the files there.
        rename_plugin::clear_memory_for_test();
        let again = Torrents::start(offline(&state)).await.unwrap();
        until("it was checked at the new paths", 30, || {
            again
                .stats(&hash)
                .is_ok_and(|s| s.phase == Phase::Finished && s.done == total)
        })
        .await;
        assert!(
            !out.join("Season 1").exists(),
            "nothing made at the old name"
        );
        again.stop().await;
        seeder.stop().await;
    }

    /// #1648: while it is added again with its pieces kept (a file ticked while it downloads),
    /// what the window reads never drops below what it had: not out of the session between the
    /// delete and the add, not 0 % while librqbit checks a sample of the pieces kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn readd_reads_what_it_had_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..1_000_003u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..200_001u32).map(|i| (i % 13) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let torrent = make_torrent(&src).await;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().expect("seeder listens");

        let leecher = Torrents::start(offline(&tmp.path().join("s2")))
            .await
            .unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        leecher.set_download_limit(Some(64 * 1024));
        let h2 = leecher
            .add(&torrent, &out, None, vec![addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let before = loop {
            let s = leecher.stats(&h2).unwrap();
            assert_ne!(s.phase, Phase::Finished, "never seen halfway: {s:?}");
            if s.phase == Phase::Downloading && s.done >= s.total / 4 {
                break s;
            }
            assert!(std::time::Instant::now() < deadline, "too slow: {s:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        // The window's readings, 2 ms apart, from just before the re-add until its own numbers
        // are back. The re-add is run a step at a time and left where the torrent is out of the
        // session until the watch has read it there: left to itself it is back in about 2 ms,
        // between two of the watch's readings (#2002).
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let pause = || tokio::time::sleep(Duration::from_millis(2));
        let mut seen = Vec::new();
        let mut look = |waiting_for: &str| {
            let s = leecher
                .seen(&h2)
                .unwrap_or_else(|| panic!("reading {}: out of the session", seen.len()));
            assert!(
                std::time::Instant::now() < deadline,
                "never {waiting_for}: {s:?}"
            );
            let phase = s.phase;
            seen.push(s);
            phase
        };
        // Whether the watch hasn't read since `last`: nothing is put meanwhile, so each of its
        // readings is a new `Arc`.
        let unread = |last: &Option<Arc<watch::Seen>>| {
            leecher.watch.get(&h2).as_ref().map(Arc::as_ptr) == last.as_ref().map(Arc::as_ptr)
        };
        let mut readd = std::pin::pin!(leecher.readd(&h2, &torrent, false));
        // Out of the session: the re-add stays there while it isn't run. It holds librqbit's
        // persistence lock, so nothing else is added or removed in this session meanwhile.
        while leecher.has(&h2) {
            look("out of the session");
            let step =
                std::future::poll_fn(|cx| std::task::Poll::Ready(readd.as_mut().poll(cx))).await;
            assert!(step.is_pending(), "over before it was out: {step:?}");
            pause().await;
        }
        // Two readings of the watch's there: the first may have begun before the delete.
        for _ in 0..2 {
            let last = leecher.watch.get(&h2);
            while unread(&last) {
                look("read out of the session");
                pause().await;
            }
        }
        look("read out of the session");
        assert!(!leecher.has(&h2), "back before the watch read it");
        // Run to its end. Back and checked: the reading that finds it so ends the re-add.
        let (readded, ()) = tokio::join!(readd, async {
            while !matches!(
                look("its own numbers again"),
                Phase::Downloading | Phase::Finished
            ) {
                pause().await;
            }
        });
        readded.unwrap();
        // And a reading of the watch's own after that.
        let had = leecher.watch.get(&h2);
        while unread(&had) {
            look("read again");
            pause().await;
        }
        look("read again");
        // Never less than the reading before it (the watch's readings lag librqbit's by up to
        // one, so not against `before` itself).
        let (mut done, mut files) = (0, 0);
        for (i, s) in seen.iter().enumerate() {
            let in_files: u64 = s.file_done.iter().sum();
            assert!(
                s.done >= done && in_files >= files,
                "reading {i}: {} of {} (files {in_files}), {done} (files {files}) before: {s:?}",
                s.done,
                s.total,
            );
            assert_eq!(s.total, before.total, "reading {i}: {s:?}");
            (done, files) = (s.done, in_files);
        }
        let last = seen.last().unwrap();
        assert!(
            matches!(last.phase, Phase::Downloading | Phase::Finished),
            "its own numbers again: {last:?}"
        );
        assert!(
            leecher.readding.lock().unwrap().is_empty(),
            "the re-add is over"
        );

        seeder.stop().await;
        leecher.stop().await;
    }

    /// #1648: only a reading of the handle that came back ends a re-add. The handle taken out of
    /// the session says Error and 0 bytes once it is deleted, and the watch's thread reads it
    /// when it listed the session's torrents before the delete: that read as back and checked,
    /// so the row went, then came back at 0 %.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_reading_of_its_new_handle_ends_a_readd() {
        async fn finished(t: &Torrents, hash: &str) -> Stats {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            loop {
                let s = t.stats(hash).unwrap();
                if s.phase == Phase::Finished {
                    return s;
                }
                assert!(std::time::Instant::now() < deadline, "never checked: {s:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 96 * 1024]).unwrap();
        let torrent = make_torrent(&src).await;
        let session = Torrents::start(offline(&tmp.path().join("session")))
            .await
            .unwrap();
        let hash = session
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let had = finished(&session, &hash).await;
        let old = session.session.get(id(&hash).unwrap()).unwrap();
        session.readd(&hash, &torrent, false).await.unwrap();
        finished(&session, &hash).await;
        let new = session.session.get(id(&hash).unwrap()).unwrap();

        // A re-add of it, as `readd_now` remembers one.
        let r = Readding::new(std::collections::HashMap::from([(
            hash.clone(),
            Before {
                stats: had.clone(),
                chosen: None,
                handle: old.clone(),
                swarm: None,
            },
        )]));
        // The handle taken out: as before, and the re-add goes on.
        let read = read_one(&old, &hash, &session.checks, &r).stats;
        assert_eq!((read.phase, read.done), (Phase::Checking, had.done));
        assert!(r.lock().unwrap().contains_key(&hash));
        // The handle that came back, checked: librqbit's numbers, and the re-add is over.
        let read = read_one(&new, &hash, &session.checks, &r).stats;
        assert_eq!((read.phase, read.done), (Phase::Finished, had.done));
        assert!(r.lock().unwrap().is_empty());
        session.stop().await;
    }

    /// #1648: a piece map that can't be written back is given up after its tries, and said
    /// (a warning); one that can is written.
    #[tokio::test]
    async fn a_piece_map_written_back_or_given_up() {
        // The warning shows with `--nocapture`.
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let tmp = tempfile::tempdir().unwrap();
        let map = tmp.path().join("x.bitv");
        assert!(put_piece_map_tries(&map, &[0xf0], 3, Duration::from_millis(1)).await);
        assert_eq!(std::fs::read(&map).unwrap(), [0xf0]);
        // Its folder is a file: never writable.
        let blocked = map.join("y.bitv");
        let at = std::time::Instant::now();
        assert!(!put_piece_map_tries(&blocked, &[0xf0], 3, Duration::from_millis(1)).await);
        assert!(at.elapsed() < Duration::from_secs(5));
        assert!(!blocked.exists());
    }

    /// A finished torrent taken out of the session, the session started again (the app stops
    /// it while idle): a file ticked then is made and gets its bytes from the parts file, with
    /// no peer to ask, when the torrent is added again with it ticked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_ticked_on_a_finished_torrent_out_of_the_session_comes_from_its_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..300_001u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..120_003u32).map(|i| (i % 13) as u8).collect();
        let c: Vec<u8> = b"a small file that shares the last piece of b.bin".to_vec();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        std::fs::write(src.join("c.txt"), &c).unwrap();
        let torrent = make_torrent(&src).await;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().expect("seeder listens");
        let index = |name: &str| meta.files.iter().position(|f| f.path.ends_with(name));
        let (ia, ib, ic) = (
            index("a.bin").unwrap(),
            index("b.bin").unwrap(),
            index("c.txt").unwrap(),
        );
        assert!(
            ia < ib && ib < ic,
            "listed by name, so c.txt shares b.bin's last piece"
        );
        let state = tmp.path().join("s2");
        let session = state.join("session");
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        let make = |i: usize| {
            let path = out.join(&meta.files[i].path);
            authorized_storage::PreparedFile {
                index: i,
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .unwrap(),
                path,
            }
        };
        let guarded = || {
            let mut config = offline(&state);
            config.require_authorization = true;
            config
        };

        // b.bin downloaded alone, then the finished torrent leaves the session, which stops.
        let leecher = Torrents::start(guarded()).await.unwrap();
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ib)],
                parted: vec![ia, ic],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let h2 = leecher
            .add(&torrent, &out, Some(vec![ib]), vec![addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while leecher.stats(&h2).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "no transfer");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        leecher.remove(&h2, false).await.unwrap();
        leecher.stop().await;
        seeder.stop().await;
        authorized_storage::forget(&session, &h2);
        assert!(!out.join(&meta.files[ic].path).exists());
        assert!(
            authorized_storage::has_parts(&session, &h2, ic),
            "c.txt's bytes are in its parts file, on the disk"
        );

        // c.txt ticked: a new session, the torrent added again with it ticked, no peer.
        let again = Torrents::start(guarded()).await.unwrap();
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ib), make(ic)],
                parted: vec![ia],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let h3 = again
            .add(&torrent, &out, Some(vec![ib, ic]), Vec::new(), true)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while again.stats(&h3).unwrap().phase == Phase::Checking {
            assert!(std::time::Instant::now() < deadline, "never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(std::fs::read(out.join(&meta.files[ic].path)).unwrap(), c);
        assert_eq!(std::fs::read(out.join(&meta.files[ib].path)).unwrap(), b);
        assert!(!authorized_storage::has_parts(&session, &h3, ic));
        assert!(!out.join(&meta.files[ia].path).exists());
        let s = again.stats(&h3).unwrap();
        assert_eq!(s.done, s.total, "every ticked byte there: {s:?}");

        again.remove(&h3, false).await.unwrap();
        authorized_storage::remove_parts(&session, &h3).unwrap();
        authorized_storage::forget(&session, &h3);
        again.stop().await;
    }

    /// #965: download directly into a shared folder, recheck there after restart,
    /// and remove the torrent's files without removing unrelated files or the root.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn direct_layout_downloads_resumes_and_keeps_internal_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("Set");
        std::fs::create_dir_all(source.join("sub")).unwrap();
        let a = vec![7u8; 100_000];
        let b = vec![11u8; 50_000];
        std::fs::write(source.join("a.bin"), &a).unwrap();
        std::fs::write(source.join("sub/b.bin"), &b).unwrap();
        let torrent = make_torrent(&source).await;
        let seed = Torrents::start(offline(&tmp.path().join("seed-state")))
            .await
            .unwrap();
        let meta = seed
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        seed.add(&torrent, &source, None, Vec::new(), false)
            .await
            .unwrap();
        let only_b = meta
            .files
            .iter()
            .position(|f| f.path == Path::new("sub/b.bin"))
            .unwrap();
        for (case, selected) in [None, Some(vec![only_b])].into_iter().enumerate() {
            let output =
                meta.folder_in_with_subfolder(&tmp.path().join(format!("shared{case}")), false);
            std::fs::create_dir_all(&output).unwrap();
            std::fs::write(output.join("unrelated.txt"), b"keep me").unwrap();
            let state = tmp.path().join(format!("download-state{case}"));
            let download = Torrents::start(offline(&state)).await.unwrap();
            let hash = download
                .add(
                    &torrent,
                    &output,
                    selected.clone(),
                    vec![seed.listen_addr().unwrap()],
                    false,
                )
                .await
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while download.stats(&hash).unwrap().phase != Phase::Finished {
                assert!(
                    std::time::Instant::now() < deadline,
                    "direct-layout transfer timed out"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if selected.is_none() {
                assert_eq!(std::fs::read(output.join("a.bin")).unwrap(), a);
            }
            assert_eq!(std::fs::read(output.join("sub/b.bin")).unwrap(), b);
            assert!(!output.join("Set").exists(), "no added outer folder");
            download.stop().await;
            let restored = Torrents::start(offline(&state)).await.unwrap();
            for old in restored.hashes() {
                restored.remove(&old, false).await.unwrap();
            }
            // The app restores its resolved folder from downloads.json; no re-appending the name.
            restored
                .add(&torrent, &output, selected.clone(), Vec::new(), true)
                .await
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let stats = restored.stats(&hash).unwrap();
                if stats.phase == Phase::Paused && stats.done == stats.total {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "restored files were not found"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            restored.remove(&hash, false).await.unwrap();
            assert_eq!(
                std::fs::read(output.join("unrelated.txt")).unwrap(),
                b"keep me"
            );
            assert!(output.join("sub/b.bin").exists());
            restored.stop().await;
        }
        seed.stop().await;
    }

    /// #2080: with some files unticked (`only_files`), `done` and `total` count only the chosen
    /// files (so finishing a subset reports `chosen / chosen`, never the full torrent size).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stats_exclude_unticked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        let a = vec![3u8; 100_000];
        let b = vec![9u8; 50_000];
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let torrent = make_torrent(&src).await;
        let seed = Torrents::start(offline(&tmp.path().join("seed-state")))
            .await
            .unwrap();
        let meta = seed
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        assert_eq!(meta.total(), (a.len() + b.len()) as u64);
        seed.add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let ia = meta
            .files
            .iter()
            .position(|f| f.path == Path::new("a.bin"))
            .unwrap();
        let ib = meta
            .files
            .iter()
            .position(|f| f.path == Path::new("b.bin"))
            .unwrap();

        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        let leecher = Torrents::start(offline(&tmp.path().join("dl-state")))
            .await
            .unwrap();
        let hash = leecher
            .add(
                &torrent,
                &out,
                Some(vec![ib]),
                vec![seed.listen_addr().unwrap()],
                false,
            )
            .await
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let b_size = b.len() as u64;
        loop {
            let st = leecher.stats(&hash).unwrap();
            assert_eq!(
                st.total, b_size,
                "only chosen file counts toward total: {st:?}"
            );
            assert!(
                st.done <= b_size,
                "unticked file bytes leaked into done: {st:?}"
            );
            if st.phase == Phase::Finished {
                assert_eq!(st.done, b_size, "finished chosen file: {st:?}");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "transfer timed out");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        leecher.refresh(&hash);
        let seen = leecher.seen(&hash).unwrap();
        assert_eq!((seen.done, seen.total), (b_size, b_size));

        // Stop the seeder before ticking `a.bin` so it cannot download; `total` rises to full
        // size while `done` matches the checked file bytes (only `b.bin` plus any boundary piece).
        seed.stop().await;
        leecher
            .choose(&hash, &HashSet::from([ia, ib]))
            .await
            .unwrap();
        let both = leecher.stats(&hash).unwrap();
        assert_eq!(both.total, (a.len() + b.len()) as u64);
        assert!(both.done >= b_size && both.done < both.total);
        assert_eq!(both.done, both.file_done.iter().sum::<u64>());

        leecher.stop().await;
    }

    /// The app's Recheck of a finished torrent that left the session: added again paused, it
    /// checks every piece and ends Paused and whole. Also after a restart of the session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn recheck_of_a_released_torrent_checks_it_all() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("big.bin"), vec![9u8; 512 * 1024 * 1024]).unwrap();
        let torrent = make_torrent(&src).await;
        let state = tmp.path().join("session");
        let wait = |t: &Torrents, hash: &str, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let mut last = None;
            loop {
                let st = t.stats(hash).unwrap();
                if st.phase == Phase::Paused && st.done == st.total {
                    return;
                }
                if last.as_ref() != Some(&(st.phase, st.done)) {
                    eprintln!("{what}: {:?} {} / {}", st.phase, st.done, st.total);
                    last = Some((st.phase, st.done));
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{what}: stuck at {st:?}"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let s1 = Torrents::start(offline(&state)).await.unwrap();
        let hash = s1
            .add(&torrent, &src, None, Vec::new(), true)
            .await
            .unwrap();
        wait(&s1, &hash, "first check");
        // Released when finished, then Recheck adds it again paused.
        s1.remove(&hash, false).await.unwrap();
        s1.add(&torrent, &src, None, Vec::new(), true)
            .await
            .unwrap();
        wait(&s1, &hash, "recheck after release");
        // Recheck while it is in the session (readd).
        s1.readd(&hash, &torrent, true).await.unwrap();
        wait(&s1, &hash, "recheck in session");
        s1.stop().await;
        // A new session restores it (session.json); the app removes it, then Recheck adds it.
        let s2 = Torrents::start(offline(&state)).await.unwrap();
        for h in s2.hashes() {
            s2.remove(&h, false).await.unwrap();
        }
        s2.add(&torrent, &src, None, Vec::new(), true)
            .await
            .unwrap();
        wait(&s2, &hash, "recheck after restart");
        s2.stop().await;
    }

    /// Paused while it checks its files, a torrent finishes the check and is then paused:
    /// librqbit's own pause stopped the check and left it Initializing for good, which the app
    /// showed as "Checking 17%" forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pausing_during_the_check_lets_it_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("big.bin"), vec![7u8; 256 * 1024 * 1024]).unwrap();
        let torrent = make_torrent(&src).await;
        let session = Torrents::start(offline(&tmp.path().join("session")))
            .await
            .unwrap();
        let hash = session
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        session.pause(&hash).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let st = session.stats(&hash).unwrap();
            if st.phase == Phase::Paused && st.done == st.total {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the check never finished: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        session.stop().await;
    }

    /// A Start clicked during the check takes back the pause clicked before it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn starting_during_the_check_takes_the_pause_back() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("big.bin"), vec![5u8; 256 * 1024 * 1024]).unwrap();
        let torrent = make_torrent(&src).await;
        let session = Torrents::start(offline(&tmp.path().join("session")))
            .await
            .unwrap();
        let hash = session
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        session.pause(&hash).await.unwrap();
        session.resume(&hash).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let st = session.stats(&hash).unwrap();
            if st.phase == Phase::Finished {
                break;
            }
            assert!(st.phase != Phase::Paused, "the Start was lost: {st:?}");
            assert!(
                std::time::Instant::now() < deadline,
                "never finished: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // And it stays started.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(session.stats(&hash).unwrap().phase, Phase::Finished);
        session.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn removing_finished_torrent_releases_file_while_session_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("data.bin"), vec![42u8; 64 * 1024]).unwrap();
        let torrent = make_torrent(&src).await;
        let session = Torrents::start(offline(&tmp.path().join("session")))
            .await
            .unwrap();
        let hash = session
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while session.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(
                std::time::Instant::now() < deadline,
                "torrent never finished"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        session.remove(&hash, false).await.unwrap();
        let original = src.join("data.bin");
        let moved = src.join("released.bin");
        std::fs::rename(&original, &moved).unwrap();
        assert!(moved.is_file());
        assert!(session.listen_addr().is_some(), "session remains running");
        session.stop().await;
    }

    /// #693: what the window reads (`seen` and the rest) follows the session without asking
    /// librqbit: known from the add on, moving by itself, and changed at once by a pause or a
    /// removal made here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_window_s_numbers_follow_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 96 * 1024]).unwrap();
        std::fs::write(src.join("b.bin"), vec![9u8; 32 * 1024]).unwrap();
        let torrent = make_torrent(&src).await;
        let session = Torrents::start(offline(&tmp.path().join("session")))
            .await
            .unwrap();
        let hash = session
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        assert!(session.seen(&hash).is_some(), "known as soon as added");
        assert!(
            session.seen(&hash.to_ascii_uppercase()).is_some(),
            "by its hash in either case"
        );
        assert!(
            session
                .set_torrent_limits(&hash, Some(1 << 20), None)
                .is_ok(),
            "its limits can be set at once"
        );
        assert_eq!(session.torrent_limits(&hash), Some((Some(1 << 20), None)));
        assert_eq!(session.seen_files(&hash), session.files(&hash));
        // Checked and finished by the watch's own readings.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while session.seen(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "never seen finished");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let st = session.seen(&hash).unwrap();
        assert_eq!((st.done, st.total), (128 * 1024, 128 * 1024));
        // Per file, in the torrent's order (the folder's listing order, which differs by system).
        let sizes: Vec<u64> = session
            .seen_files(&hash)
            .unwrap()
            .0
            .iter()
            .map(|f| f.size)
            .collect();
        assert_eq!(st.file_done, sizes);
        // Its details come with the next reading once asked for.
        session.seen_swarm(&hash);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let swarm = loop {
            let s = session.seen_swarm(&hash);
            if !s.pieces.is_empty() {
                break s;
            }
            assert!(std::time::Instant::now() < deadline, "details never read");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(swarm.pieces, session.pieces(&hash));
        assert_eq!(swarm.trackers, session.trackers(&hash));
        // A pause and a removal show at once, not at the next reading.
        session.pause(&hash).await.unwrap();
        assert_eq!(session.seen(&hash).unwrap().phase, Phase::Paused);
        session.remove(&hash, false).await.unwrap();
        assert!(session.seen(&hash).is_none());
        tokio::time::sleep(watch::EVERY * 3).await;
        assert!(session.seen(&hash).is_none(), "still gone after readings");
        session.stop().await;
    }

    /// #39: a torrent's piece order is librqbit's in-order one until set; set, it is kept when
    /// the torrent is added again (Add trackers, Recheck).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_piece_order_is_set_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        let bytes = torrent_naming("fine.bin");
        let hash = t
            .add(&bytes, &tmp.path().join("out"), None, Vec::new(), true)
            .await
            .unwrap();
        assert_eq!(t.order(&hash), Some(PieceOrder::default()));
        t.set_order(&hash, PieceOrder::RarestFirst).unwrap();
        assert_eq!(t.order(&hash), Some(PieceOrder::RarestFirst));
        t.readd(&hash, &bytes, false).await.unwrap();
        assert_eq!(t.order(&hash), Some(PieceOrder::RarestFirst), "kept");
        assert!(
            t.set_order(&"0".repeat(40), PieceOrder::RarestFirst)
                .is_err()
        );
        t.stop().await;
    }

    /// #2738: a torrent's file priorities hold from its add, are changed while it runs, and are
    /// kept when it is added again (Add trackers, Recheck); trailing Normal ones are dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn file_priorities_are_set_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        let bytes = torrent_naming("fine.bin");
        let hash = torrent_hash(&bytes).unwrap();
        t.set_priorities(&hash, vec![2, 0, 0]);
        let hash = t
            .add(&bytes, &tmp.path().join("out"), None, Vec::new(), true)
            .await
            .unwrap();
        assert_eq!(t.priorities(&hash), [2], "from the add on");
        t.set_priorities(&hash.to_ascii_uppercase(), vec![1]);
        assert_eq!(t.priorities(&hash), [1]);
        t.readd(&hash, &bytes, false).await.unwrap();
        assert_eq!(t.priorities(&hash), [1], "kept");
        t.set_priorities(&hash, vec![0]);
        assert!(t.priorities(&hash).is_empty());
        t.readd(&hash, &bytes, true).await.unwrap();
        assert!(t.priorities(&hash).is_empty(), "all Normal again");
        t.stop().await;
        assert_eq!(
            FilePriority::of_level(FilePriority::High.level()),
            FilePriority::High
        );
        assert_eq!(
            FilePriority::of_level(FilePriority::Maximum.level()),
            FilePriority::Maximum
        );
        assert_eq!(FilePriority::Skip.level(), FilePriority::Normal.level());
    }

    /// #2738: on a swarm on this computer (one seeder sending 256 KiB/s), three files of the
    /// same size arrive in their priorities' order, Maximum, then High, then Normal, whatever
    /// their names say; given before the add (as the app does at Start, in order), set while
    /// it is paused (rarest first), or changed while its pieces arrive (the next piece asked
    /// for follows the new ones).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn higher_priority_files_arrive_first() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        for (name, fill) in [("a.bin", 1u8), ("b.bin", 2), ("c.bin", 3)] {
            std::fs::write(src.join(name), vec![fill; 256 * 1024]).unwrap();
        }
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        wait_for(&seeder, &hash, "checked", 20, |s| {
            s.phase == Phase::Finished
        })
        .await;
        seeder.set_upload_limit(Some(256 * 1024));
        let addr = seeder.listen_addr().expect("seeder listens");
        // The files' indexes (the torrent lists them in the folder's order, which differs by
        // system).
        let at = |name: &str| {
            meta.files
                .iter()
                .position(|f| f.path.ends_with(name))
                .unwrap()
        };
        let (a, b, c) = (at("a.bin"), at("b.bin"), at("c.bin"));
        let levels = |want: [(usize, FilePriority); 3]| {
            let mut v = vec![0u8; 3];
            for (i, p) in want {
                v[i] = p.level();
            }
            v
        };
        // The order each file finished in, by its index.
        async fn finish_order(t: &Torrents, hash: &str, total: u64) -> Vec<usize> {
            let mut done: Vec<usize> = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while done.len() < 3 {
                let s = t.stats(hash).unwrap();
                for (i, d) in s.file_done.iter().enumerate() {
                    if *d == total && !done.contains(&i) {
                        done.push(i);
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "never finished: {s:?}"
                );
                // sleep-ok: a pause between polls of the stats, under the deadline above.
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            done
        }
        for (round, (want, before_add)) in [
            (
                [
                    (b, FilePriority::Maximum),
                    (c, FilePriority::High),
                    (a, FilePriority::Normal),
                ],
                true,
            ),
            (
                [
                    (c, FilePriority::Maximum),
                    (a, FilePriority::High),
                    (b, FilePriority::Normal),
                ],
                false,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let leecher = Torrents::start(offline(&tmp.path().join(format!("l{round}"))))
                .await
                .unwrap();
            let out = tmp.path().join(format!("got{round}"));
            if before_add {
                leecher.set_priorities(&meta.info_hash, levels(want));
            }
            let h = leecher
                .add(&torrent, &out, None, vec![addr], !before_add)
                .await
                .unwrap();
            if !before_add {
                // Rarest first (the app's default) keeps to the priorities too.
                leecher.set_order(&h, PieceOrder::RarestFirst).unwrap();
                leecher.set_priorities(&h, levels(want));
                leecher.resume(&h).await.unwrap();
            }
            let order = finish_order(&leecher, &h, 256 * 1024).await;
            assert_eq!(
                order,
                want.map(|(i, _)| i),
                "round {round}: files finished in priority order"
            );
            leecher.remove(&h, false).await.unwrap();
            leecher.stop().await;
        }
        // Changed while its pieces arrive: started Maximum a, High b, Normal c, then once a's
        // first pieces are there, Maximum c and Normal a. The leecher takes 64 KiB/s: it asks
        // for each piece as its limit lets it (else it asks for every piece at once, the peer's
        // window being larger than this torrent), and a takes four seconds, so the change is
        // made well before a is whole.
        let leecher = Torrents::start(offline(&tmp.path().join("l2")))
            .await
            .unwrap();
        leecher.set_download_limit(Some(64 * 1024));
        leecher.set_priorities(
            &meta.info_hash,
            levels([
                (a, FilePriority::Maximum),
                (b, FilePriority::High),
                (c, FilePriority::Normal),
            ]),
        );
        let h = leecher
            .add(&torrent, &tmp.path().join("got2"), None, vec![addr], false)
            .await
            .unwrap();
        let total = 256 * 1024;
        let first = wait_for(&leecher, &h, "a's first piece", 30, |s| {
            s.file_done.get(a).is_some_and(|d| *d > 0)
        })
        .await;
        assert_eq!(
            (first.file_done[b], first.file_done[c]),
            (0, 0),
            "a first, as set at the add"
        );
        let want = [
            (c, FilePriority::Maximum),
            (b, FilePriority::High),
            (a, FilePriority::Normal),
        ];
        leecher.set_priorities(&h, levels(want));
        let changed = leecher.stats(&h).unwrap();
        assert!(
            changed.file_done[a] <= total / 2,
            "the change came while a's pieces arrived: {changed:?}"
        );
        assert_eq!(
            finish_order(&leecher, &h, total).await,
            want.map(|(i, _)| i),
            "changed while downloading: the new priorities' order"
        );
        leecher.remove(&h, false).await.unwrap();
        leecher.stop().await;
        seeder.stop().await;
    }

    /// #39, more torrent actions: adding again with trackers added keeps the pieces and the
    /// torrent's state; Recheck reads every piece again (a damaged one is found); a paused
    /// torrent stays paused; Reannounce leaves it as it was; the magnet link has its trackers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn readd_keeps_or_rechecks_the_pieces() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..120_000u32).map(|i| (i % 13) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let torrent = make_torrent(&src).await;
        let t = Torrents::start(offline(&tmp.path().join("s")))
            .await
            .unwrap();
        let hash = t
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let settled = |want: Phase| {
            let t = &t;
            let hash = hash.clone();
            async move {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let s = t.stats(&hash).unwrap();
                    if s.phase == want {
                        return s;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "never {want:?}: {s:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        };
        assert_eq!(settled(Phase::Finished).await.done, 420_000);
        t.set_torrent_limits(&hash, None, Some(64 * 1024)).unwrap();

        // Trackers added: the same torrent, finished, its own limit kept, the trackers listed.
        let tracker = "http://tracker.example/announce".to_owned();
        let more = trackers::add(&torrent, std::slice::from_ref(&tracker)).unwrap();
        t.readd(&hash, &more, false).await.unwrap();
        assert_eq!(settled(Phase::Finished).await.done, 420_000);
        assert_eq!(t.trackers(&hash), std::slice::from_ref(&tracker));
        assert_eq!(t.torrent_limits(&hash), Some((None, Some(64 * 1024))));
        t.reannounce(&hash).await.unwrap();
        assert_eq!(settled(Phase::Finished).await.done, 420_000);

        // A piece damaged on disk: Recheck finds it (and fetches nothing offline).
        let mut damaged = a.clone();
        damaged[100_000..100_100].fill(0xff);
        std::fs::write(src.join("a.bin"), &damaged).unwrap();
        t.pause(&hash).await.unwrap();
        t.readd(&hash, &more, true).await.unwrap();
        let s = settled(Phase::Paused).await;
        assert!(s.done < 420_000, "the damaged piece is missing: {s:?}");
        assert!(s.done >= 420_000 - 2 * 16 * 1024, "only it: {s:?}");
        assert!(!t.pieces(&hash).iter().all(|p| *p));
        // Paused stays paused; Reannounce doesn't start it.
        t.reannounce(&hash).await.unwrap();
        assert_eq!(t.stats(&hash).unwrap().phase, Phase::Paused);

        let link = magnet_link(&more).unwrap();
        assert_eq!(
            link,
            format!("magnet:?xt=urn:btih:{hash}&dn=set&tr=http%3A%2F%2Ftracker.example%2Fannounce")
        );
        assert_eq!(magnet_link(b"junk"), None);
        t.stop().await;
    }

    /// #39: two torrents added at the same moment are both in the session. (librqbit gave both
    /// the id 0 and answered the second with the first's handle: it was never added.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_torrents_added_at_once_are_both_there() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        let (a, b) = (torrent_naming("a.bin"), torrent_naming("b.bin"));
        let (oa, ob) = (tmp.path().join("out-a"), tmp.path().join("out-b"));
        let (ha, hb) = tokio::join!(
            t.add(&a, &oa, None, Vec::new(), true),
            t.add(&b, &ob, None, Vec::new(), true),
        );
        let (ha, hb) = (ha.unwrap(), hb.unwrap());
        assert_ne!(ha, hb);
        assert!(t.has(&ha) && t.has(&hb), "both in the session");
        let mut all = t.hashes();
        all.sort();
        let mut want = vec![ha, hb];
        want.sort();
        assert_eq!(all, want);
        t.stop().await;
    }

    /// #39: many torrents added at once, each from a task of its own, are all in the session,
    /// each its own, and no add waits for another. librqbit gives each a torrent id of its own
    /// (rqbit #711): it used to give them the same one, and the later ones got the first's
    /// handle, so MDM let only one add in at a time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_torrents_added_at_once_are_all_there() {
        let tmp = tempfile::tempdir().unwrap();
        let t = std::sync::Arc::new(
            Torrents::start(offline(&tmp.path().join("state")))
                .await
                .unwrap(),
        );
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(16));
        let adds: Vec<_> = (0..16)
            .map(|i| {
                let (t, gate) = (t.clone(), gate.clone());
                let out = tmp.path().join(format!("out-{i}"));
                tokio::spawn(async move {
                    let torrent = torrent_naming(&format!("{i}.bin"));
                    gate.wait().await;
                    t.add(&torrent, &out, None, Vec::new(), true).await
                })
            })
            .collect();
        let mut got = Vec::new();
        for add in adds {
            got.push(add.await.unwrap().expect("every add succeeds"));
        }
        let mut want: Vec<String> = (0..16)
            .map(|i| {
                librqbit::torrent_from_bytes(&torrent_naming(&format!("{i}.bin")))
                    .unwrap()
                    .info_hash
                    .as_string()
            })
            .collect();
        want.sort();
        got.sort();
        assert_eq!(got, want, "each add answered with its own torrent");
        let mut all = t.hashes();
        all.sort();
        assert_eq!(all, want, "all of them in the session");
        // Saved under ids of their own: a restart finds all of them.
        t.stop().await;
        drop(t);
        let again = Torrents::start(offline(&tmp.path().join("state")))
            .await
            .unwrap();
        let mut back = again.hashes();
        back.sort();
        assert_eq!(back, want, "all of them back after a restart");
        again.stop().await;
    }

    /// #39: what a seeder sends is held back by the session's upload limit, then by its
    /// torrent's own one; the seeder counts what it sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn upload_limits_hold_the_seeder_back() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("up");
        std::fs::create_dir_all(&src).unwrap();
        let data: Vec<u8> = (0..1_048_576u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(src.join("data.bin"), &data).unwrap();
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().expect("seeder listens");

        // 1 MiB at 256 KiB/s: about 3 s after the first second's burst; unlimited, well under 1.
        for (n, by_torrent) in [(1, false), (2, true)] {
            if by_torrent {
                seeder.set_upload_limit(None);
                seeder
                    .set_torrent_limits(&hash, None, Some(256 * 1024))
                    .unwrap();
            } else {
                seeder.set_upload_limit(Some(256 * 1024));
                assert_eq!(seeder.upload_limit(), Some(256 * 1024));
            }
            let leecher = Torrents::start(offline(&tmp.path().join(format!("l{n}"))))
                .await
                .unwrap();
            let out = meta.folder_in(&tmp.path().join(format!("got{n}")));
            let t = std::time::Instant::now();
            let h2 = leecher
                .add(&torrent, &out, None, vec![addr], false)
                .await
                .unwrap();
            let deadline = t + Duration::from_secs(40);
            while leecher.stats(&h2).unwrap().phase != Phase::Finished {
                assert!(std::time::Instant::now() < deadline, "no transfer ({n})");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let secs = t.elapsed().as_secs_f64();
            assert!(
                secs >= 2.0,
                "1 MiB under a 256 KiB/s upload limit ({}) took {secs:.2}s",
                if by_torrent {
                    "the torrent's"
                } else {
                    "the session's"
                }
            );
            leecher.stop().await;
        }
        assert!(
            seeder.stats(&hash).unwrap().uploaded >= 2 * data.len() as u64,
            "the seeder counts what it sent"
        );
        seeder.stop().await;
    }

    /// #39: a torrent's own limit holds it back, the session's stays as it was, and the bytes
    /// it fetched are counted (the app leaves file downloads the global cap's rest by them).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrents_own_limit_holds_it_back() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("one");
        std::fs::create_dir_all(&src).unwrap();
        let data: Vec<u8> = (0..1_048_576u32).map(|i| (i % 241) as u8).collect();
        std::fs::write(src.join("data.bin"), &data).unwrap();
        let torrent = make_torrent(&src).await;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let addr = seeder.listen_addr().expect("seeder listens");

        let leecher = Torrents::start(offline(&tmp.path().join("s2")))
            .await
            .unwrap();
        let out = meta.folder_in(&tmp.path().join("got"));
        let h2 = leecher
            .add(&torrent, &out, None, vec![addr], true)
            .await
            .unwrap();
        assert_eq!(leecher.torrent_limits(&h2), Some((None, None)));
        // 1 MiB at 256 KiB/s: about 3 s after the first second's burst.
        leecher
            .set_torrent_limits(&h2, Some(256 * 1024), None)
            .unwrap();
        assert_eq!(leecher.torrent_limits(&h2), Some((Some(256 * 1024), None)));
        leecher.set_torrent_limits(&h2, Some(1), None).unwrap();
        assert_eq!(
            leecher.torrent_limits(&h2),
            Some((Some(MIN_RATE), None)),
            "never under one block a second"
        );
        leecher
            .set_torrent_limits(&h2, Some(256 * 1024), None)
            .unwrap();
        assert_eq!(leecher.download_limit(), None, "the session's untouched");
        assert!(matches!(
            leecher.set_torrent_limits(&"0".repeat(40), None, None),
            Err(TorrentError::Unknown)
        ));

        let t = std::time::Instant::now();
        leecher.resume(&h2).await.unwrap();
        let deadline = t + Duration::from_secs(40);
        let fetched = loop {
            let s = leecher.stats(&h2).unwrap();
            if s.phase == Phase::Finished {
                break s.fetched;
            }
            assert!(std::time::Instant::now() < deadline, "no transfer: {s:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let secs = t.elapsed().as_secs_f64();
        assert!(secs >= 2.0, "1 MiB at 256 KiB/s took {secs:.2}s");
        assert!(fetched >= data.len() as u64, "fetched {fetched}");
        let got = std::fs::read(out.join(&meta.files[0].path)).unwrap();
        assert!(got == data, "the file arrived whole");
        seeder.stop().await;
        leecher.stop().await;
    }

    /// #3670: what arrived and its speed are counted block by block, while the piece they
    /// belong to isn't done: the app's speeds and the command line's are read from them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_arrives_counts_before_its_piece_is_done() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("big");
        std::fs::create_dir_all(&src).unwrap();
        let data: Vec<u8> = (0..4_194_304u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("data.bin"), &data).unwrap();
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
        let options = librqbit::CreateTorrentOptions {
            name: Some("big"),
            trackers: Vec::new(),
            piece_length: Some(4 << 20),
        };
        let made = librqbit::create_torrent(&src, options, &spawner)
            .await
            .unwrap();
        let torrent = made.as_bytes().unwrap().to_vec();

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        until("the seeder checked", 20, || {
            seeder.stats(&hash).unwrap().phase == Phase::Finished
        })
        .await;
        let addr = seeder.listen_addr().expect("seeder listens");

        let leecher = Torrents::start(offline(&tmp.path().join("s2")))
            .await
            .unwrap();
        // The one piece takes 7 s: a second's worth comes at once, the rest at this pace.
        leecher.set_download_limit(Some(512 * 1024));
        leecher
            .add(&torrent, &tmp.path().join("got"), None, vec![addr], false)
            .await
            .unwrap();
        until("blocks counted, with their speed", 30, || {
            let s = leecher.stats(&hash).unwrap();
            // Until the first look at the disk is over, `done` is how much of it was looked at.
            if s.phase == Phase::Checking {
                return false;
            }
            assert_eq!(s.done, 0, "the piece was done first: {s:?}");
            s.fetched >= 1 << 20 && s.down_speed > 0.0
        })
        .await;
        seeder.stop().await;
        leecher.stop().await;
    }

    /// A DHT node on loopback for tests: it answers every query with itself and the `gone` nodes
    /// as the nodes it knows (their ids next to the target, so they get asked), and a
    /// `get_peers` with `peer` (BEP 5, enough for librqbit).
    async fn dht_node_with(peer: SocketAddr, gone: Vec<SocketAddr>) -> SocketAddr {
        dht_node_counting(peer, gone, Default::default()).await
    }

    /// [`dht_node_with`], counting in `named` the times it answered with `peer`.
    async fn dht_node_counting(
        peer: SocketAddr,
        gone: Vec<SocketAddr>,
        named: Arc<AtomicUsize>,
    ) -> SocketAddr {
        let sock = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = sock.local_addr().unwrap();
        let compact = |a: SocketAddr| match a {
            SocketAddr::V4(a) => [a.ip().octets().as_slice(), &a.port().to_be_bytes()].concat(),
            SocketAddr::V6(_) => unreachable!("loopback IPv4"),
        };
        tokio::spawn(async move {
            let id = [0x42u8; 20];
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                    continue;
                };
                let q = &buf[..n];
                // The transaction id: "1:t" then its length and bytes.
                let Some(at) = q.windows(3).position(|w| w == b"1:t") else {
                    continue;
                };
                let rest = &q[at + 3..];
                let Some(colon) = rest.iter().position(|b| *b == b':') else {
                    continue;
                };
                let Some(len) = std::str::from_utf8(&rest[..colon])
                    .ok()
                    .and_then(|l| l.parse::<usize>().ok())
                    .filter(|l| colon + 1 + l <= rest.len())
                else {
                    continue;
                };
                let mut nodes = id.to_vec();
                nodes.extend(compact(addr));
                let target = q
                    .windows(11)
                    .position(|w| w == b"6:target20:")
                    .and_then(|i| q.get(i + 11..i + 31));
                if let Some(target) = target {
                    for (k, g) in gone.iter().enumerate() {
                        let mut near = target.to_vec();
                        near[19] ^= k as u8 + 1;
                        nodes.extend(near);
                        nodes.extend(compact(*g));
                    }
                }
                let mut r = b"d1:rd2:id20:".to_vec();
                r.extend(id);
                r.extend(format!("5:nodes{}:", nodes.len()).as_bytes());
                r.extend(nodes);
                if q.windows(11).any(|w| w == b"9:get_peers") {
                    r.extend(b"5:token2:tk6:valuesl6:");
                    r.extend(compact(peer));
                    r.extend(b"e");
                    named.fetch_add(1, Ordering::Relaxed);
                }
                r.extend(format!("e1:t{len}:").as_bytes());
                r.extend(&rest[colon + 1..colon + 1 + len]);
                r.extend(b"1:y1:re");
                let _ = sock.send_to(&r, from).await;
            }
        });
        addr
    }

    /// #92: a magnet's file list comes through the DHT after nodes that are gone answered with
    /// an ICMP "port unreachable". On Windows that error makes the DHT socket's next receive
    /// fail, and librqbit's DHT (9.0.1, in MDM 0.2.4) stopped for the rest of the session on it:
    /// a magnet the trackers didn't serve then never resolved. The lookup counts what it got.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_magnet_resolves_through_the_dht_after_unreachable_nodes() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 100_000]).unwrap();
        std::fs::write(src.join("b.bin"), vec![9u8; 50_000]).unwrap();
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Nodes that are gone: nothing listens there any more, so each request to one comes
        // back as an ICMP error.
        let gone = (0..7)
            .map(|_| {
                std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                    .unwrap()
                    .local_addr()
                    .unwrap()
            })
            .collect();
        let node = dht_node_with(seeder.listen_addr().expect("seeder listens"), gone).await;
        let leecher = Torrents::start(Config {
            dht: true,
            dht_bootstrap: Some(vec![node.to_string()]),
            ..offline(&tmp.path().join("s2"))
        })
        .await
        .unwrap();
        // Its bootstrap asks them; their errors come back while nothing else arrives.
        tokio::time::sleep(Duration::from_secs(1)).await;

        let lookup = Lookup::default();
        let t = std::time::Instant::now();
        let meta = leecher
            .metadata(
                &Source::Magnet(format!("magnet:?xt=urn:btih:{hash}")),
                Duration::from_secs(20),
                Some(&lookup),
            )
            .await
            .unwrap();
        let took = t.elapsed();
        assert_eq!(meta.info_hash, hash);
        assert_eq!(meta.total(), 150_000);
        let s = lookup.status();
        assert!(s.dht && s.trackers == 0, "{s:?}");
        assert!(s.from_dht >= 1 && s.peers >= 1 && s.connected >= 1, "{s:?}");
        assert!(s.dht_nodes >= 1, "the node it asked is known: {s:?}");
        // librqbit asks again each second while its DHT knows no node; then it is at once.
        assert!(
            took < Duration::from_secs(10),
            "the file list took {took:?}"
        );
        eprintln!("#92: the file list through the DHT in {took:?}");
        seeder.stop().await;
        leecher.stop().await;
    }

    /// A peer on this computer that the DHT names is left alone: like a tracker there
    /// (`trackers`), it would let a torrent make MDM connect into the network it sits in. A
    /// test's session (`offline`) is given the same peer by the same node, and asks it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_peer_on_this_computer_that_the_dht_names_is_not_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 100_000]).unwrap();
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let named = Arc::new(AtomicUsize::new(0));
        let node = dht_node_counting(
            seeder.listen_addr().expect("seeder listens"),
            Vec::new(),
            named.clone(),
        )
        .await;
        // A session that listens and asks on this computer only, as a test's or as the app's.
        let session = |offline: bool, dir: &str| {
            Torrents::start(Config {
                offline,
                listen_ip: Some(Ipv4Addr::LOCALHOST.into()),
                upnp: false,
                lsd: false,
                dht_bootstrap: Some(vec![node.to_string()]),
                require_authorization: false,
                ..Config::new(tmp.path().join(dir))
            })
        };
        let magnet = Source::Magnet(format!("magnet:?xt=urn:btih:{hash}"));

        let test = session(true, "s2").await.unwrap();
        let meta = test
            .metadata(&magnet, Duration::from_secs(20), None)
            .await
            .expect("a test's session asks the peer the DHT names");
        assert_eq!(meta.info_hash, hash);
        test.stop().await;

        let before = named.load(Ordering::Relaxed);
        let app = session(false, "s3").await.unwrap();
        let lookup = Lookup::default();
        // A test's session has the file list in well under a second.
        let got = app
            .metadata(&magnet, Duration::from_secs(3), Some(&lookup))
            .await;
        let s = lookup.status();
        assert!(
            named.load(Ordering::Relaxed) > before,
            "the DHT named the peer to the app's session: {s:?}"
        );
        assert!(got.is_err(), "the peer was asked for the file list: {s:?}");
        assert_eq!((s.from_dht, s.peers), (0, 0), "{s:?}");
        seeder.stop().await;
        app.stop().await;
    }

    #[tokio::test]
    async fn junk_is_not_a_torrent() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Torrents::start(Config {
            listen: false,
            ..offline(tmp.path())
        })
        .await
        .unwrap();
        let err = t
            .metadata(
                &Source::File(b"not a torrent".to_vec()),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TorrentError::NotATorrent), "{err}");
    }

    /// #517: a renamed single-file torrent writes its bytes to the new name on disk (never
    /// creating the original name), checks against the new file, and resumes at the new name
    /// across a session restart. An unchanged single-file torrent writes nothing to `renames.json`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn renamed_single_file_torrent_writes_checks_and_resumes_at_new_name() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        std::fs::create_dir_all(&src).unwrap();
        let orig_file = src.join("original.bin");
        let data: Vec<u8> = (0..180_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&orig_file, &data).unwrap();
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
        let torrent = librqbit::create_torrent(
            &orig_file,
            librqbit::CreateTorrentOptions {
                name: None,
                trackers: Vec::new(),
                piece_length: Some(16 * 1024),
            },
            &spawner,
        )
        .await
        .unwrap()
        .as_bytes()
        .unwrap()
        .to_vec();

        let seeder = Torrents::start(offline(&tmp.path().join("seeder")))
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let seed_addr = seeder.listen_addr().expect("seeder listens");

        let leech_state = tmp.path().join("leecher");
        let session_dir = leech_state.join("session");
        // 1. Unchanged name: `sync_renamed_file` does not create `renames.json`.
        rename_plugin::sync_renamed_file(
            &session_dir,
            &hash,
            &torrent,
            std::path::Path::new("original.bin"),
        );
        assert!(
            !session_dir.join("renames.json").exists(),
            "unchanged name does not write renames.json"
        );

        // 2. Changed name: `sync_renamed_file` records the rename in `renames.json`.
        rename_plugin::sync_renamed_file(
            &session_dir,
            &hash,
            &torrent,
            std::path::Path::new("renamed_video.mp4"),
        );
        assert!(
            session_dir.join("renames.json").exists(),
            "changed name writes renames.json"
        );

        // 3. Download to `out`: writes to `renamed_video.mp4`, never `original.bin`.
        let out = tmp.path().join("out");
        let leecher = Torrents::start(offline(&leech_state)).await.unwrap();
        let got_hash = leecher
            .add(&torrent, &out, None, vec![seed_addr], false)
            .await
            .unwrap();
        assert_eq!(got_hash, hash);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while leecher.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(
                std::time::Instant::now() < deadline,
                "leecher never finished: {:?}",
                leecher.stats(&hash)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !out.join("original.bin").exists(),
            "original name is never created"
        );
        assert_eq!(
            std::fs::read(out.join("renamed_video.mp4")).unwrap(),
            data,
            "renamed file holds the downloaded bytes"
        );
        let (files, _, _) = leecher.files(&hash).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, PathBuf::from("renamed_video.mp4"));
        leecher.stop().await;

        // 4. Restart the session with a cold in-memory cache: reloads from `renames.json`,
        // resumes at `renamed_video.mp4`, and rechecks the renamed file on disk.
        rename_plugin::clear_memory_for_test();
        let resumed = Torrents::start(offline(&leech_state)).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while resumed
            .stats(&hash)
            .map_or(true, |s| s.phase != Phase::Finished)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "resumed session never reached Finished: {:?}",
                resumed.stats(&hash)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(resumed.stats(&hash).unwrap().done, data.len() as u64);

        // Full recheck (`readd(..., true)`) verifies pieces against `renamed_video.mp4`.
        resumed.readd(&hash, &torrent, true).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while resumed
            .stats(&hash)
            .map_or(true, |s| s.phase != Phase::Finished)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "recheck never finished: {:?}",
                resumed.stats(&hash)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(resumed.stats(&hash).unwrap().done, data.len() as u64);
        // The lists read without waiting (the progress window's, Files...) name it the new way
        // too after the restart: the renames are loaded as the session starts.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let seen = loop {
            if let Some((files, _, _)) = resumed.seen_files(&hash) {
                break files;
            }
            assert!(std::time::Instant::now() < deadline, "never seen");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, PathBuf::from("renamed_video.mp4"));

        resumed.stop().await;
        seeder.stop().await;
    }

    /// A UDP tracker's name may lead anywhere once looked up: only its addresses on the
    /// internet are sent to, as the trackers a torrent names are checked.
    #[test]
    fn udp_trackers_are_sent_to_only_on_the_internet() {
        let filter = udp_tracker_filter(false).expect("a filter");
        for local in [
            "127.0.0.1:6969",
            "[::1]:6969",
            "192.168.1.1:6969",
            "10.0.0.1:1337",
            "169.254.169.254:80",
            "[fd00::1]:6969",
            "[::ffff:127.0.0.1]:6969",
            "0.0.0.0:6969",
        ] {
            assert!(!filter(local.parse().unwrap()), "{local}");
        }
        for public in ["8.8.8.8:6969", "[2001:4860:4860::8888]:6969"] {
            assert!(filter(public.parse().unwrap()), "{public}");
        }
        assert!(udp_tracker_filter(true).is_none());
    }

    /// #1384: what the session listens on, as Torrent settings say: TCP and uTP by default, on
    /// the adapter's address or device when one is chosen, nothing with a proxy (SOCKS5 carries
    /// TCP only, and librqbit's uTP socket is the listener's: no listener, no uTP at all).
    #[test]
    fn the_listener_follows_the_settings() {
        use std::net::IpAddr;
        let dir = PathBuf::from("state");
        let utp = |l: &ListenerOptions| matches!(l.mode, ListenerMode::TcpAndUtp);

        let default = listener(&Config::new(dir.clone()), 51413).expect("listens");
        assert!(utp(&default), "{default:?}");
        assert!(default.listen_addr.ip().is_unspecified());
        assert_eq!(default.listen_addr.port(), 51413);
        assert!(default.enable_upnp_port_forwarding && !default.ipv4_only);

        let off = Config {
            utp: false,
            ..Config::new(dir.clone())
        };
        let off = listener(&off, 0).unwrap();
        assert!(matches!(off.mode, ListenerMode::TcpOnly), "{off:?}");

        let proxied = Config {
            proxy: Some("socks5://127.0.0.1:1080".into()),
            ..Config::new(dir.clone())
        };
        assert!(listener(&proxied, 0).is_none(), "no listener, so no uTP");
        let not_listening = Config {
            listen: false,
            ..Config::new(dir.clone())
        };
        assert!(listener(&not_listening, 0).is_none());

        // Windows: on the adapter's address, IPv4 only, no UPnP.
        let ip: IpAddr = Ipv4Addr::new(10, 8, 0, 2).into();
        let address = listener(
            &Config {
                bind: Some(Bind::Address(ip)),
                ..Config::new(dir.clone())
            },
            0,
        )
        .unwrap();
        assert!(utp(&address));
        assert_eq!(address.listen_addr.ip(), ip);
        assert!(address.ipv4_only && !address.enable_upnp_port_forwarding);

        // Linux and macOS: on every address, the device bound by the session
        // (`bind_device_name`, which librqbit gives the uTP socket too).
        let device = listener(
            &Config {
                bind: Some(Bind::Device {
                    name: "tun0".into(),
                    v4_only: true,
                }),
                ..Config::new(dir.clone())
            },
            0,
        )
        .unwrap();
        assert!(utp(&device));
        assert!(device.ipv4_only && !device.enable_upnp_port_forwarding);

        // Tests and test tools: loopback.
        let offline = listener(&offline(&dir), 0).unwrap();
        assert!(utp(&offline));
        assert_eq!(offline.listen_addr.ip(), IpAddr::from(Ipv4Addr::LOCALHOST));
        assert!(!offline.enable_upnp_port_forwarding);
    }

    /// #1384: a peer that takes only uTP (as many libtorrent and uTorrent peers do) is reached
    /// and downloaded from, also after a uTP packet went to a closed port first (on Windows the
    /// "port unreachable" that comes back used to stop uTP for the whole session); with uTP off
    /// in Torrent settings it isn't reached at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_peer_on_utp_only_is_reached() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let data: Vec<u8> = (0..600_000u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(src.join("a.bin"), &data).unwrap();
        let torrent = make_torrent(&src).await;
        // The seeder: librqbit itself, on uTP only.
        let seeder = Session::new_with_opts(
            tmp.path().join("s1"),
            SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                ipv4_only: true,
                listen: Some(ListenerOptions {
                    mode: ListenerMode::UtpOnly,
                    listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                    ipv4_only: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let seeding = seeder
            .add_torrent(
                AddTorrent::from_bytes(torrent.clone()),
                Some(AddTorrentOptions {
                    output_folder: Some(src.to_string_lossy().into_owned()),
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !seeding.stats().finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let seed_addr = seeder.listen_addr().expect("seeder listens");

        // uTP off: TCP is refused, and nothing else is tried.
        let tcp_only = Torrents::start(Config {
            utp: false,
            ..offline(&tmp.path().join("s2"))
        })
        .await
        .unwrap();
        let h = tcp_only
            .add(
                &torrent,
                &tmp.path().join("no"),
                None,
                vec![seed_addr],
                false,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        let s = tcp_only.stats(&h).unwrap();
        assert!(s.fetched == 0 && s.peers_live == 0, "{s:?}");
        tcp_only.stop().await;

        // uTP on (the default). First a peer at a closed port: TCP refused, then a uTP packet
        // that comes back as "port unreachable".
        let leecher = Torrents::start(offline(&tmp.path().join("s3")))
            .await
            .unwrap();
        let closed = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let other = tmp.path().join("other").join("set");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("b.bin"), b"another torrent").unwrap();
        let other_torrent = make_torrent(&other).await;
        leecher
            .add(
                &other_torrent,
                &tmp.path().join("o"),
                None,
                vec![closed],
                false,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;

        let out = tmp.path().join("got");
        let h = leecher
            .add(&torrent, &out, None, vec![seed_addr], false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut kinds = Vec::new();
        loop {
            for p in leecher.peers(&h) {
                if !kinds.contains(&p.kind) {
                    kinds.push(p.kind);
                }
            }
            let s = leecher.stats(&h).unwrap();
            if s.phase == Phase::Finished {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no transfer: {s:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let file = [out.join("a.bin"), out.join("set").join("a.bin")]
            .into_iter()
            .find(|p| p.exists())
            .expect("the file was written");
        assert_eq!(std::fs::read(file).unwrap(), data);
        assert!(
            !kinds.is_empty() && kinds.iter().all(|k| k.as_deref() == Some("utp")),
            "{kinds:?}"
        );
        leecher.stop().await;
        seeder.stop().await;
    }

    /// #2738: the peers connected are told apart: to the one downloading, the other has the
    /// whole torrent (a seed) and was called by it; to the one sharing, the other is no seed
    /// and called in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn connected_seeds_are_told_from_the_other_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("apart");
        std::fs::create_dir_all(&src).unwrap();
        let data: Vec<u8> = (0..1_048_576u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(src.join("data.bin"), &data).unwrap();
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(Config {
            utp: false,
            ..offline(&tmp.path().join("s1"))
        })
        .await
        .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        wait_for(&seeder, &hash, "checked", 20, |s| {
            s.phase == Phase::Finished
        })
        .await;
        // 1 MiB at 64 KiB/s: the download lasts while both sides are read.
        seeder.set_upload_limit(Some(64 * 1024));
        let addr = seeder.listen_addr().expect("seeder listens");
        // It doesn't listen: only it can have called the other.
        let leecher = Torrents::start(Config {
            listen: false,
            utp: false,
            ..offline(&tmp.path().join("s2"))
        })
        .await
        .unwrap();
        let h = leecher
            .add(&torrent, &tmp.path().join("got"), None, vec![addr], false)
            .await
            .unwrap();
        wait_for(&leecher, &h, "connected to the seed", 30, |s| {
            s.phase == Phase::Downloading && s.peers_live == 1 && s.seeds_live == 1
        })
        .await;
        wait_for(&seeder, &hash, "connected to the other", 30, |s| {
            s.peers_live == 1 && s.seeds_live == 0
        })
        .await;
        let (of_leecher, of_seeder) = (leecher.peers(&h), seeder.peers(&hash));
        assert_eq!(of_leecher.len(), 1, "{of_leecher:?}");
        assert!(!of_leecher[0].incoming, "{of_leecher:?}");
        assert_eq!(of_seeder.len(), 1, "{of_seeder:?}");
        assert!(of_seeder[0].incoming, "{of_seeder:?}");
        leecher.stop().await;
        seeder.stop().await;
    }

    /// A link to `to` on loopback that the test cuts and restores, as a network that drops
    /// and comes back: cut, its connections are closed and new ones closed as soon as they are
    /// accepted (a dial on a dead network fails at once). Every dial through it is counted
    /// once it was decided: a dial counted while cut was refused already, whatever the test
    /// does next.
    struct Link {
        addr: SocketAddr,
        up: tokio::sync::watch::Sender<bool>,
        dials: Arc<AtomicUsize>,
    }

    impl Link {
        async fn to(to: SocketAddr) -> Link {
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let up = tokio::sync::watch::Sender::new(true);
            let dials = Arc::new(AtomicUsize::new(0));
            let (state, counter) = (up.subscribe(), dials.clone());
            tokio::spawn(async move {
                while let Ok((mut down, _)) = listener.accept().await {
                    if !*state.borrow() {
                        drop(down);
                        counter.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let mut state = state.clone();
                    tokio::spawn(async move {
                        let Ok(mut peer) = tokio::net::TcpStream::connect(to).await else {
                            return;
                        };
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut down, &mut peer) => {}
                            _ = state.wait_for(|up| !*up) => {}
                        }
                    });
                }
            });
            Link { addr, up, dials }
        }

        fn dials(&self) -> usize {
            self.dials.load(Ordering::SeqCst)
        }
    }

    /// `t`'s torrent `h` once `done` says so, polled; it fails after `secs`.
    async fn wait_for(
        t: &Torrents,
        h: &str,
        what: &str,
        secs: u64,
        done: impl Fn(&Stats) -> bool,
    ) -> Stats {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let s = t.stats(h).unwrap();
            if done(&s) {
                return s;
            }
            assert!(std::time::Instant::now() < deadline, "never {what}: {s:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Once `done` holds, polled; it fails after `secs`.
    async fn until(what: &str, secs: u64, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "never {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Once `t`'s torrent `h` is finished; not in 30 s, it fails with how far it is and its peers.
    async fn finishes(t: &Torrents, h: &str, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = t.stats(h);
            if s.as_ref().is_ok_and(|s| s.phase == Phase::Finished) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never finished {what}: {s:?}, peers {:?}, in librqbit {:?}",
                t.peers(h),
                peer_states(t, h)
            );
            // sleep-ok: a pause between polls, under the deadline above
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// `t`'s torrent `h`'s peers by their state in librqbit: (queued, connecting, live, dead).
    /// It tells when a refused dial was taken as a failure, which the link can't.
    fn peer_states(t: &Torrents, h: &str) -> (u32, u32, u32, u32) {
        let s = t.session.get(id(h).unwrap()).unwrap().stats();
        s.live.map_or((0, 0, 0, 0), |l| {
            let p = &l.snapshot.peer_stats;
            (p.queued, p.connecting, p.live, p.dead)
        })
    }

    /// ikatson/rqbit#363: a network that drops (Wi-Fi, sleep, a VPN switching) kills every peer
    /// connection, and each dead peer waits out a backoff that climbs while the network is gone
    /// (10-20 s, then 60-120 s, ... up to an hour): back on the network, the torrent stayed
    /// stalled. Told the network came back (librqbit's watcher does it on a new address, a wake
    /// or the DHT answering again; on loopback nothing changes, so the test tells it), the
    /// session dials its dead peer at once, once: the download goes on within seconds, with no
    /// burst of reconnects.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_picks_up_at_once_when_the_network_comes_back() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("net");
        std::fs::create_dir_all(&src).unwrap();
        let data: Vec<u8> = (0..1_048_576u32).map(|i| (i % 233) as u8).collect();
        std::fs::write(src.join("data.bin"), &data).unwrap();
        let torrent = make_torrent(&src).await;
        let seeder = Torrents::start(Config {
            utp: false,
            ..offline(&tmp.path().join("s1"))
        })
        .await
        .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while seeder.stats(&hash).unwrap().phase != Phase::Finished {
            assert!(std::time::Instant::now() < deadline, "seeder never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // 1 MiB at 64 KiB/s: the download lasts while the network drops and comes back.
        seeder.set_upload_limit(Some(64 * 1024));
        let link = Link::to(seeder.listen_addr().expect("seeder listens")).await;

        // The leecher doesn't listen: the seeder can't reach it around the link.
        let leecher = Torrents::start(Config {
            listen: false,
            utp: false,
            ..offline(&tmp.path().join("s2"))
        })
        .await
        .unwrap();
        let out = tmp.path().join("got");
        let h = leecher
            .add(&torrent, &out, None, vec![link.addr], false)
            .await
            .unwrap();
        // Downloading from the peer: while the torrent is first checked, `done` counts the
        // bytes checked (the whole size within moments, with nothing on disk), so `done` alone
        // could read as a download that was over before the cut.
        wait_for(&leecher, &h, "downloading", 30, |s| {
            s.phase == Phase::Downloading && s.peers_live == 1 && s.fetched >= 64 * 1024
        })
        .await;

        // The network drops: the peer dies, and its retry (10-20 s later) is refused, so the
        // next one is a minute or more away. Each stage waits for the session to have taken
        // the failure (the peer dead, nothing dialing), never for a span of time.
        link.up.send_replace(false);
        let dead = || peer_states(&leecher, &h) == (0, 0, 0, 1);
        until("the peer dead after the cut", 10, dead).await;
        let cut = leecher.stats(&h).unwrap();
        let dials_at_cut = link.dials();
        until("the peer dialed again during the cut", 40, || {
            link.dials() > dials_at_cut
        })
        .await;
        until("the retry taken as refused", 10, dead).await;
        // Bytes received, not `done`: a piece received before the cut may still be written
        // and checked after it.
        let stalled = leecher.stats(&h).unwrap();
        assert_eq!(stalled.fetched, cut.fetched, "nothing came around the cut");

        // Back: on its own the torrent stays stalled (the peer's backoff runs on). An absence
        // has no signal to wait for: 2 s are watched, and a slow computer can't bring the
        // next retry (60 s or more after the refusal) into them.
        link.up.send_replace(true);
        let dials = link.dials();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            leecher.stats(&h).unwrap().fetched,
            stalled.fetched,
            "still stalled"
        );
        assert_eq!(link.dials(), dials, "no dial without the change");

        // Told: the dead peer is dialed at once, and the download goes on: within 20 s, where
        // its backoff would have waited a minute or more.
        let told = std::time::Instant::now();
        assert!(leecher.session.network_changed(), "the change acted");
        wait_for(&leecher, &h, "downloading again", 20, |s| {
            s.fetched > stalled.fetched
        })
        .await;
        let resumed = told.elapsed();
        wait_for(&leecher, &h, "well on again", 30, |s| {
            s.done >= stalled.done + 128 * 1024
        })
        .await;
        eprintln!(
            "resumed {:.2} s after the change; dials: {} before the cut, {} during it, {} after",
            resumed.as_secs_f64(),
            dials_at_cut,
            dials - dials_at_cut,
            link.dials() - dials
        );
        assert_eq!(link.dials() - dials, 1, "one dial for the change, no storm");
        leecher.stop().await;
        seeder.stop().await;
    }

    /// Whether any handle of this process has `path` open (None: this system can't say).
    /// Windows: an open that shares nothing fails while any other handle is open. Linux: an
    /// entry of /proc/self/fd leads to it.
    fn held(path: &Path) -> Option<bool> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(path)
                    .is_err(),
            )
        }
        #[cfg(target_os = "linux")]
        {
            let want = std::fs::canonicalize(path).ok()?;
            Some(
                std::fs::read_dir("/proc/self/fd")
                    .ok()?
                    .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
                    .any(|p| p == want),
            )
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = path;
            None
        }
    }

    /// A seeder on loopback of a torrent of two files (1 MiB, a few bytes), uploading slowly
    /// enough for a download to be paused half-way; and the leecher's grant for them, as the
    /// app gives it at Start (`prepare_storage`): handles opened without following a link,
    /// opened again (never made) by `reopen`.
    struct Swarm {
        tmp: tempfile::TempDir,
        seeder: Torrents,
        torrent: Vec<u8>,
        meta: Meta,
        data: Vec<u8>,
        out: PathBuf,
        state: PathBuf,
    }

    impl Swarm {
        async fn new() -> Swarm {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("seed").join("set");
            std::fs::create_dir_all(&src).unwrap();
            let data: Vec<u8> = (0..1_048_576u32).map(|i| (i % 241) as u8).collect();
            std::fs::write(src.join("data.bin"), &data).unwrap();
            std::fs::write(src.join("notes.txt"), b"notes").unwrap();
            let torrent = make_torrent(&src).await;
            let seeder = Torrents::start(offline(&tmp.path().join("s1")))
                .await
                .unwrap();
            let meta = seeder
                .metadata(
                    &Source::File(torrent.clone()),
                    Duration::from_secs(10),
                    None,
                )
                .await
                .unwrap();
            let hash = seeder
                .add(&torrent, &src, None, Vec::new(), false)
                .await
                .unwrap();
            wait_for(&seeder, &hash, "checked", 20, |s| {
                s.phase == Phase::Finished
            })
            .await;
            // 1 MiB at 256 KiB/s: about 4 s, paused well before the end.
            seeder.set_upload_limit(Some(256 * 1024));
            let out = meta.folder_in(&tmp.path().join("got"));
            let state = tmp.path().join("s2");
            Swarm {
                tmp,
                seeder,
                torrent,
                meta,
                data,
                out,
                state,
            }
        }

        fn path(&self, name: &str) -> PathBuf {
            let i = self
                .meta
                .files
                .iter()
                .position(|f| f.path.ends_with(name))
                .unwrap();
            self.out.join(&self.meta.files[i].path)
        }

        /// What the app hands the engine at Start: every file, made if `create`.
        fn prepared(&self, create: bool) -> std::io::Result<Vec<authorized_storage::PreparedFile>> {
            let mut files = Vec::new();
            for (index, f) in self.meta.files.iter().enumerate() {
                let path = self.out.join(&f.path);
                if create {
                    std::fs::create_dir_all(path.parent().unwrap())?;
                }
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(create)
                    .truncate(false)
                    .open(&path)?;
                files.push(authorized_storage::PreparedFile { index, path, file });
            }
            Ok(files)
        }

        fn grant(&self, create: bool) {
            let (out, meta) = (self.out.clone(), self.meta.clone());
            let swarm_out = self.out.clone();
            let reopen = Arc::new(move || {
                // Opened again where they are, never made.
                meta.files
                    .iter()
                    .enumerate()
                    .map(|(index, f)| -> std::io::Result<_> {
                        let path = swarm_out.join(&f.path);
                        let file = std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&path)?;
                        Ok(authorized_storage::PreparedFile { index, path, file })
                    })
                    .collect::<std::io::Result<Vec<_>>>()
            });
            authorized_storage::authorize(
                &self.state.join("session"),
                &self.meta.info_hash,
                &out,
                self.prepared(create).unwrap(),
                reopen,
            );
        }

        async fn leecher(&self) -> Torrents {
            let mut config = offline(&self.state);
            config.require_authorization = true;
            Torrents::start(config).await.unwrap()
        }
    }

    /// ikatson/rqbit#369: a paused torrent holds none of its files, so another program can
    /// rename, move or delete them (on Windows too); started again (granted again, as at
    /// Start), it finishes where they are; finished and shared, it holds them read-only
    /// (Windows: a program that keeps writers out reads it) and they can be renamed while
    /// seeded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_paused_torrent_lets_go_of_its_files() {
        let swarm = Swarm::new().await;
        let addr = swarm.seeder.listen_addr().expect("seeder listens");
        let leecher = swarm.leecher().await;
        swarm.grant(true);
        let hash = leecher
            .add(&swarm.torrent, &swarm.out, None, vec![addr], false)
            .await
            .unwrap();
        let data = swarm.path("data.bin");
        wait_for(&leecher, &hash, "half-way", 30, |s| {
            s.done >= 256 * 1024 && s.phase == Phase::Downloading
        })
        .await;
        assert_ne!(held(&data), Some(false), "open while it downloads");

        leecher.pause(&hash).await.unwrap();
        let paused = leecher.stats(&hash).unwrap();
        assert_eq!(paused.phase, Phase::Paused);
        assert!(paused.done < paused.total, "paused half-way: {paused:?}");
        assert_ne!(held(&data), Some(true), "a paused torrent holds no handle");
        assert_ne!(held(&swarm.path("notes.txt")), Some(true));
        // Another program renames it (Explorer, a script) and puts it back.
        let moved = swarm.tmp.path().join("moved.bin");
        std::fs::rename(&data, &moved).expect("renaming the paused file");
        std::fs::rename(&moved, &data).unwrap();

        // Start: granted again, as the app does (`prepare_storage`), then resumed.
        swarm.grant(false);
        leecher.resume(&hash).await.unwrap();
        wait_for(&leecher, &hash, "finished", 60, |s| {
            s.phase == Phase::Finished
        })
        .await;
        assert_eq!(std::fs::read(&data).unwrap(), swarm.data);
        assert_eq!(std::fs::read(swarm.path("notes.txt")).unwrap(), b"notes");

        // Finished and still shared (Keep sharing).
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let mut copy = Vec::new();
            std::io::Read::read_to_end(
                &mut std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0x1) // FILE_SHARE_READ: refused while anyone can write it
                    .open(&data)
                    .expect("a reader that keeps writers out"),
                &mut copy,
            )
            .unwrap();
            assert_eq!(copy, swarm.data);
        }
        std::fs::rename(&data, &moved).expect("renaming the seeded file");
        std::fs::rename(&moved, &data).unwrap();

        leecher.remove(&hash, false).await.unwrap();
        authorized_storage::forget(&swarm.state.join("session"), &hash);
        leecher.stop().await;
        swarm.seeder.stop().await;
    }

    /// A file deleted while its torrent was paused, made again empty by the next Start (as
    /// `prepare_for` makes a missing file): it isn't the file the pieces are in, so nothing is
    /// written into it as though it held them; the torrent stops saying a file changed while it
    /// was paused. (The app takes such a torrent out and adds it again, which checks it.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_made_again_while_paused_is_not_written_into() {
        let swarm = Swarm::new().await;
        let addr = swarm.seeder.listen_addr().expect("seeder listens");
        let leecher = swarm.leecher().await;
        swarm.grant(true);
        let hash = leecher
            .add(&swarm.torrent, &swarm.out, None, vec![addr], false)
            .await
            .unwrap();
        wait_for(&leecher, &hash, "half-way", 30, |s| {
            s.done >= 256 * 1024 && s.phase == Phase::Downloading
        })
        .await;
        leecher.pause(&hash).await.unwrap();
        let data = swarm.path("data.bin");
        std::fs::remove_file(&data).expect("deleting the paused file");

        swarm.grant(true);
        leecher.resume(&hash).await.unwrap();
        let s = wait_for(&leecher, &hash, "stopped", 30, |s| s.phase == Phase::Error).await;
        let error = s.error.unwrap_or_default();
        assert!(error.contains("moved, deleted or replaced"), "{error}");
        assert_eq!(
            std::fs::metadata(&data).unwrap().len(),
            0,
            "nothing written into the new file"
        );

        leecher.remove(&hash, false).await.unwrap();
        authorized_storage::forget(&swarm.state.join("session"), &hash);
        leecher.stop().await;
        swarm.seeder.stop().await;
    }

    /// #2079: releasing a finished torrent keeps its `.bitv` piece map so ticking another file
    /// after the session stopped fastresumes instead of hashing or fetching the torrent again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ticking_a_file_after_release_fastresumes_without_refetching() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        let a: Vec<u8> = (0..1_050_000u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..40_000u32).map(|i| (i % 13) as u8).collect();
        let c: Vec<u8> = (0..32_000u32).map(|i| (i % 7) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        std::fs::write(src.join("c.bin"), &c).unwrap();
        let torrent = make_torrent(&src).await;

        let seeder = Torrents::start(offline(&tmp.path().join("s1")))
            .await
            .unwrap();
        let meta = seeder
            .metadata(
                &Source::File(torrent.clone()),
                Duration::from_secs(10),
                None,
            )
            .await
            .unwrap();
        let hash = seeder
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        wait_for(&seeder, &hash, "seeder checked", 20, |s| {
            s.phase == Phase::Finished
        })
        .await;
        let addr = seeder.listen_addr().expect("seeder listens");
        let index = |name: &str| {
            meta.files
                .iter()
                .position(|f| f.path.ends_with(name))
                .unwrap()
        };
        let (ia, ib, ic) = (index("a.bin"), index("b.bin"), index("c.bin"));
        assert!(ia < ib && ib < ic, "b.bin separates a.bin and c.bin");

        let state = tmp.path().join("s2");
        let session = state.join("session");
        let out = meta.folder_in(&tmp.path().join("got"));
        std::fs::create_dir_all(&out).unwrap();
        let make = |i: usize| {
            let path = out.join(&meta.files[i].path);
            authorized_storage::PreparedFile {
                index: i,
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .unwrap(),
                path,
            }
        };
        let guarded = || {
            let mut config = offline(&state);
            config.require_authorization = true;
            config.open_files = Some(16);
            config
        };

        // Download only a.bin, then release (as MDM does on finish) and stop the idle session.
        let leecher = Torrents::start(guarded()).await.unwrap();
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ia)],
                parted: vec![ib, ic],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let h2 = leecher
            .add(&torrent, &out, Some(vec![ia]), vec![addr], false)
            .await
            .unwrap();
        wait_for(&leecher, &h2, "a.bin finished", 30, |s| {
            s.phase == Phase::Finished
        })
        .await;
        leecher.release(&h2).await.unwrap();
        assert!(!leecher.has(&h2));
        assert_eq!(leecher.open_files(), 0);
        leecher.stop().await;
        authorized_storage::forget(&session, &h2);

        let map_path = piece_map_file(&session, &h2);
        let map = std::fs::read(&map_path).expect(".bitv preserved after release");
        let done = file_done_from_map(&torrent, &map).unwrap();
        assert_eq!(done[ia], a.len() as u64);
        assert!(done[ib] > 0 && done[ib] < b.len() as u64);
        assert_eq!(done[ic], 0);
        assert!(!out.join(&meta.files[ib].path).exists());
        assert!(!out.join(&meta.files[ic].path).exists());

        // The piece map is what the next start goes by, not a check of every piece: with one
        // piece in the middle of a.bin left out of it (one a sample check never reads, as the
        // map doesn't claim it), that piece reads as missing though it is on the disk. A full
        // check would find it there.
        let hole = 10;
        let mut holed = map.clone();
        holed[hole / 8] &= !(0x80 >> (hole % 8));
        std::fs::write(&map_path, &holed).unwrap();
        let peek = Torrents::start(guarded()).await.unwrap();
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ia), make(ic)],
                parted: vec![ib],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let hp = peek
            .add(&torrent, &out, Some(vec![ia, ic]), Vec::new(), true)
            .await
            .unwrap();
        let s = wait_for(&peek, &hp, "checked from the map", 30, |s| {
            s.phase == Phase::Paused
        })
        .await;
        assert_eq!(
            s.file_done[ia],
            a.len() as u64 - 16 * 1024,
            "the start went by the piece map, not a check of every piece: {s:?}"
        );
        peek.release(&hp).await.unwrap();
        peek.stop().await;
        authorized_storage::forget(&session, &hp);
        std::fs::write(&map_path, &map).unwrap();

        // Start a new session and tick c.bin: fastresumes a.bin and fetches only c.bin.
        let again = Torrents::start(guarded()).await.unwrap();
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ia), make(ic)],
                parted: vec![ib],
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let h3 = again
            .add(&torrent, &out, Some(vec![ia, ic]), vec![addr], false)
            .await
            .unwrap();
        let s = wait_for(&again, &h3, "c.bin finished", 30, |s| {
            s.phase == Phase::Finished
        })
        .await;
        assert!(
            s.fetched <= (c.len() as u64) + 32 * 1024,
            "fetched only the newly ticked file, not a.bin: {s:?}"
        );
        assert_eq!(std::fs::read(out.join(&meta.files[ia].path)).unwrap(), a);
        assert_eq!(std::fs::read(out.join(&meta.files[ic].path)).unwrap(), c);
        assert!(!out.join(&meta.files[ib].path).exists());
        assert!(map_path.is_file());

        // Release again, stop session, then tick b.bin (which has head + tail bytes in .parts).
        again.release(&h3).await.unwrap();
        again.stop().await;
        authorized_storage::forget(&session, &h3);
        assert!(authorized_storage::has_parts(&session, &h3, ib));

        let third = Torrents::start(guarded()).await.unwrap();
        authorized_storage::authorize_parted(
            &session,
            &meta.info_hash,
            &out,
            authorized_storage::Prepared {
                files: vec![make(ia), make(ib), make(ic)],
                parted: Vec::new(),
                ..Default::default()
            },
            Arc::new(|| Err(std::io::ErrorKind::PermissionDenied.into())),
        );
        let h4 = third
            .add(&torrent, &out, Some(vec![ia, ib, ic]), vec![addr], false)
            .await
            .unwrap();
        let s = wait_for(&third, &h4, "b.bin finished", 30, |s| {
            s.phase == Phase::Finished
        })
        .await;
        assert!(
            s.fetched <= (b.len() as u64) + 32 * 1024,
            "fetched only b.bin's missing middle, not a.bin or c.bin: {s:?}"
        );
        assert_eq!(std::fs::read(out.join(&meta.files[ia].path)).unwrap(), a);
        assert_eq!(std::fs::read(out.join(&meta.files[ib].path)).unwrap(), b);
        assert_eq!(std::fs::read(out.join(&meta.files[ic].path)).unwrap(), c);
        assert!(!authorized_storage::has_parts(&session, &h4, ib));

        third.remove(&h4, false).await.unwrap();
        assert!(!map_path.exists());
        authorized_storage::remove_parts(&session, &h4).unwrap();
        authorized_storage::forget(&session, &h4);
        third.stop().await;
        seeder.stop().await;
    }

    /// #2079: concurrency, invalidation, and missing-file fastresume safety around `release`
    /// and `clear_piece_map`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn release_serializes_ops_and_rejects_corrupt_or_cleared_fastresume() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed").join("set");
        std::fs::create_dir_all(&src).unwrap();
        // 8 pieces of 16 KiB = 128 KiB so piece 2 is separate from piece 0 checked by take(1).
        let a: Vec<u8> = (0..128 * 1024u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        let torrent = make_torrent(&src).await;

        let state = tmp.path().join("state");
        let session = state.join("session");
        let t = Torrents::start(offline(&state)).await.unwrap();
        let hash = t
            .add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        wait_for(&t, &hash, "checked", 20, |s| s.phase == Phase::Finished).await;

        // Concurrent release calls on the same hash serialize cleanly: one succeeds, one sees Unknown.
        let (r1, r2) = tokio::join!(t.release(&hash), t.release(&hash));
        assert!(
            matches!(
                (&r1, &r2),
                (Ok(()), Err(TorrentError::Unknown)) | (Err(TorrentError::Unknown), Ok(()))
            ),
            "expected one Ok and one Unknown, got ({r1:?}, {r2:?})"
        );
        let map_path = piece_map_file(&session, &hash);
        assert!(map_path.is_file());

        // Concurrent release + add after re-adding: op_lock serializes both without losing .bitv.
        t.add(&torrent, &src, None, Vec::new(), true).await.unwrap();
        wait_for(&t, &hash, "paused", 20, |s| s.phase == Phase::Paused).await;
        let (rel_res, add_res) = tokio::join!(
            t.release(&hash),
            t.add(&torrent, &src, None, Vec::new(), true)
        );
        assert!(rel_res.is_ok(), "release failed: {rel_res:?}");
        // Depending on lock acquisition order, either add ran first (duplicate error) or after release (Ok).
        if add_res.is_ok() {
            wait_for(&t, &hash, "re-added paused", 20, |s| {
                s.phase == Phase::Paused
            })
            .await;
            t.release(&hash).await.unwrap();
        }
        assert!(map_path.is_file());

        // Corrupt piece 2 on disk: clear_piece_map forces a full recheck that catches it.
        let mut damaged = a.clone();
        damaged[2 * 16 * 1024 + 10] ^= 0xff;
        std::fs::write(src.join("a.bin"), &damaged).unwrap();
        t.clear_piece_map(&hash).await;
        assert!(!map_path.exists());
        t.add(&torrent, &src, None, Vec::new(), true).await.unwrap();
        let s = wait_for(&t, &hash, "rechecked damaged", 20, |s| {
            s.phase == Phase::Paused
        })
        .await;
        assert!(
            s.done < a.len() as u64,
            "damaged piece must be detected: {s:?}"
        );

        // Restore valid file, finish, release, then truncate on disk: validate_fastresume rejects
        // stale .bitv instead of trusting missing data.
        t.remove(&hash, false).await.unwrap();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        t.add(&torrent, &src, None, Vec::new(), false)
            .await
            .unwrap();
        wait_for(&t, &hash, "restored", 20, |s| s.phase == Phase::Finished).await;
        t.release(&hash).await.unwrap();
        assert!(map_path.is_file());
        std::fs::write(src.join("a.bin"), b"").unwrap();
        t.add(&torrent, &src, None, Vec::new(), true).await.unwrap();
        let s = wait_for(&t, &hash, "truncated check", 20, |s| {
            s.phase == Phase::Paused
        })
        .await;
        assert_eq!(s.done, 0, "empty file must invalidate fastresume: {s:?}");

        t.remove(&hash, false).await.unwrap();
        t.stop().await;
    }
}
