//! Single-file torrent rename support at the librqbit storage layer (#517).
//!
//! For multi-file (directory) torrents, renaming `Meta::name` already changes the target
//! directory via `Meta::folder_in`. For single-file torrents, the bencoded `.torrent` info
//! dictionary cannot be mutated without changing the SHA-1 `info_hash`. This module wraps
//! `librqbit`'s `FilesystemStorageFactory` so that single-file torrents with a user-chosen
//! filename write, read, check, and delete directly at the renamed path on disk.
//!
//! Files and folders inside a torrent renamed later (Torrent → Files..., Rename, #2738) are kept
//! the same way, per file: `renamed_files.json` maps a torrent's hash to the new path of each
//! file whose path changed (by its index in the torrent). The storage opens each file at its
//! new path, and [`crate::files_from_bytes`] lists it there, so the torrent goes on downloading
//! and sharing the file under its new name. [`plan`] works out which files a rename moves.

use std::any::TypeId;
use std::collections::{BTreeMap, HashMap};
use std::io::IoSlice;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use librqbit::storage::filesystem::{FilesystemStorageFactory, open_files::OpenFiles};
use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{ManagedTorrentShared, TorrentMetadata};

const RENAMES_FILE: &str = "renames.json";
/// Files renamed inside a torrent: hash, then each renamed file's index and its new path.
const FILES_FILE: &str = "renamed_files.json";

/// A torrent's renamed files: index in the torrent, new path relative to its folder.
pub type FileRenames = BTreeMap<usize, PathBuf>;

fn memory_map() -> &'static Mutex<HashMap<String, String>> {
    static MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn memory_files() -> &'static Mutex<HashMap<String, FileRenames>> {
    static MAP: OnceLock<Mutex<HashMap<String, FileRenames>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The saved per-file renames, each path checked (a path that leaves the folder is dropped).
fn load_files_map(session_dir: &Path) -> HashMap<String, FileRenames> {
    std::fs::read_to_string(session_dir.join(FILES_FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, BTreeMap<usize, String>>>(&s).ok())
        .map(|map| {
            map.into_iter()
                .filter(|(k, _)| !k.trim().is_empty())
                .map(|(k, v)| {
                    let files: FileRenames = v
                        .into_iter()
                        .map(|(i, p)| (i, PathBuf::from(p)))
                        .filter(|(_, p)| crate::check_relative_path(p).is_ok())
                        .collect();
                    (k.trim().to_ascii_lowercase(), files)
                })
                .filter(|(_, v)| !v.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn save_files_map(session_dir: &Path, map: &HashMap<String, FileRenames>) -> std::io::Result<()> {
    let path = session_dir.join(FILES_FILE);
    if map.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(session_dir)?;
    let plain: HashMap<&String, BTreeMap<usize, String>> = map
        .iter()
        .map(|(k, v)| {
            (
                k,
                v.iter()
                    .map(|(i, p)| (*i, p.to_string_lossy().replace('\\', "/")))
                    .collect(),
            )
        })
        .collect();
    let json = serde_json::to_string_pretty(&plain).map_err(std::io::Error::other)?;
    let tmp = session_dir.join("renamed_files.json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)
}

/// The files renamed inside torrent `hash` (none: an empty map), as kept in memory.
pub fn renamed_files(hash: &str) -> FileRenames {
    let key = hash.trim().to_ascii_lowercase();
    memory_files()
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
        .unwrap_or_default()
}

/// [`renamed_files`], read from `session_dir` when memory doesn't have them (and kept).
pub fn renamed_files_in(session_dir: &Path, hash: &str) -> FileRenames {
    let key = hash.trim().to_ascii_lowercase();
    if let Some(files) = memory_files().lock().unwrap().get(&key) {
        return files.clone();
    }
    let files = load_files_map(session_dir).remove(&key).unwrap_or_default();
    if !files.is_empty() {
        memory_files().lock().unwrap().insert(key, files.clone());
    }
    files
}

/// Keep the new paths of files renamed inside torrent `hash` (`moved`: index, new path), saved
/// in `session_dir`. A file whose new path is its path in the torrent (`original`, by index)
/// is no longer renamed. Saved before it is kept in memory: a rename that can't be saved
/// changes nothing.
pub fn set_renamed_files(
    session_dir: &Path,
    hash: &str,
    moved: &[(usize, PathBuf)],
    original: &[PathBuf],
) -> std::io::Result<()> {
    let key = hash.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    for (_, p) in moved {
        crate::check_relative_path(p)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.why))?;
    }
    let mut map = load_files_map(session_dir);
    let files = map.entry(key.clone()).or_default();
    for (i, p) in moved {
        if original.get(*i) == Some(p) {
            files.remove(i);
        } else {
            files.insert(*i, p.clone());
        }
    }
    let now = files.clone();
    if now.is_empty() {
        map.remove(&key);
    }
    save_files_map(session_dir, &map)?;
    let mut mem = memory_files().lock().unwrap();
    if now.is_empty() {
        mem.remove(&key);
    } else {
        mem.insert(key, now);
    }
    Ok(())
}

/// What renaming a file or folder inside a torrent does: the part of the path renamed (its
/// path before and after, relative to the torrent's folder), and each file it moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub from: PathBuf,
    pub to: PathBuf,
    pub moved: Vec<(usize, PathBuf)>,
}

/// Why a rename inside a torrent can't be done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// Not a file of the torrent, or no such folder above it.
    NoSuchEntry,
    /// The torrent is one file: its name is the download's (Move/Rename).
    SingleFile,
    /// Not a plain name this system can hold (why, in English).
    BadName(&'static str),
    /// Another file or folder of the torrent already has that name (its path).
    Taken(String),
}

/// Rename part `depth` (0: the top) of file `index`'s path to `name` in a torrent whose files
/// are `files` (as [`crate::files_from_bytes`] lists them, renamed ones at their new paths):
/// the file itself when `depth` is its last part, else the folder that holds it, with every
/// file in that folder. The new name is one plain name, and no other file or folder of the
/// torrent may end up at the same path (letter case aside where the system ignores it), or a
/// file where a folder is. The same name: nothing moves.
pub fn plan(
    files: &[crate::FileEntry],
    index: usize,
    depth: usize,
    name: &str,
) -> Result<Plan, PlanError> {
    let name = name.trim();
    if files.iter().filter(|f| !f.padding).count() < 2 {
        return Err(PlanError::SingleFile);
    }
    let file = files
        .get(index)
        .filter(|f| !f.padding)
        .ok_or(PlanError::NoSuchEntry)?;
    let parts: Vec<&std::ffi::OsStr> = file.path.iter().collect();
    if depth >= parts.len() {
        return Err(PlanError::NoSuchEntry);
    }
    crate::check_single_name(name, true).map_err(|e| PlanError::BadName(e.why))?;
    if name.contains(['/', '\\']) {
        return Err(PlanError::BadName("a separator"));
    }
    let from: PathBuf = parts[..=depth].iter().collect();
    let mut to: PathBuf = parts[..depth].iter().collect();
    to.push(name);
    if from == to {
        return Ok(Plan {
            from,
            to,
            moved: Vec::new(),
        });
    }
    let moved: Vec<(usize, PathBuf)> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.padding)
        .filter_map(|(i, f)| {
            let rest = f.path.strip_prefix(&from).ok()?;
            let at = if rest.as_os_str().is_empty() {
                to.clone()
            } else {
                to.join(rest)
            };
            Some((i, at))
        })
        .collect();
    // Every file's path after the move, checked together: a clash with another file or
    // folder is refused, as a torrent naming them so would be.
    let moved_at: HashMap<usize, &PathBuf> = moved.iter().map(|(i, p)| (*i, p)).collect();
    let after = files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.padding)
        .map(|(i, f)| {
            moved_at
                .get(&i)
                .map_or(&f.path, |p| *p)
                .iter()
                .map(|c| c.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        });
    // The new name itself is plain (above), so what fails now is a clash.
    if crate::names::check(after).is_err() {
        return Err(PlanError::Taken(to.to_string_lossy().replace('\\', "/")));
    }
    Ok(Plan { from, to, moved })
}

fn load_disk_map(session_dir: &Path) -> HashMap<String, String> {
    let path = session_dir.join(RENAMES_FILE);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, String>>(&s).ok())
        .map(|mut map| {
            map.retain(|k, v| {
                !k.trim().is_empty() && crate::check_relative_path(Path::new(v.trim())).is_ok()
            });
            map
        })
        .unwrap_or_default()
}

fn save_disk_map(session_dir: &Path, map: &HashMap<String, String>) {
    let path = session_dir.join(RENAMES_FILE);
    if map.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let _ = std::fs::create_dir_all(session_dir);
    let tmp = session_dir.join("renames.json.tmp");
    if let Ok(json) = serde_json::to_string_pretty(map)
        && std::fs::write(&tmp, json).is_ok()
    {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Extract the original single-file relative path from bencoded `.torrent` bytes.
pub fn original_single_file_path(torrent: &[u8]) -> Option<PathBuf> {
    let meta = crate::parse_torrent(torrent).ok()?;
    let info = meta.info.data.validate().ok()?;
    let mut non_padding = info
        .iter_file_details()
        .filter(|f| !f.attrs().padding)
        .map(|f| f.filename.to_pathbuf());
    let first = non_padding.next()?;
    if non_padding.next().is_some() {
        return None;
    }
    Some(first)
}

/// Every file's path as the torrent names it (padding files too, by index), none renamed.
pub fn original_files(torrent: &[u8]) -> Vec<PathBuf> {
    crate::parse_torrent(torrent)
        .ok()
        .and_then(|meta| {
            let info = meta.info.data.validate().ok()?;
            Some(
                info.iter_file_details()
                    .map(|f| f.filename.to_pathbuf())
                    .collect(),
            )
        })
        .unwrap_or_default()
}

/// Extract the original torrent name from bencoded `.torrent` bytes.
pub fn original_torrent_name(torrent: &[u8]) -> Option<String> {
    let meta = crate::parse_torrent(torrent).ok()?;
    let info = meta.info.data.validate().ok()?;
    info.name().map(|n| n.to_string())
}

/// Load and validate all saved renames from `renames.json` in `session_dir` into memory.
pub fn load_into_memory(session_dir: &Path) {
    let map = load_disk_map(session_dir);
    let mut mem = memory_map().lock().unwrap();
    for (k, v) in map {
        mem.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
    }
    drop(mem);
    let files = load_files_map(session_dir);
    let mut mem = memory_files().lock().unwrap();
    for (k, v) in files {
        mem.insert(k, v);
    }
}

/// Record a custom relative file name for a single-file torrent `hash`.
pub fn set_renamed_file(session_dir: &Path, hash: &str, relative_path: &str) {
    let key = hash.trim().to_ascii_lowercase();
    let val = relative_path.trim().to_owned();
    if key.is_empty() || crate::check_relative_path(Path::new(&val)).is_err() {
        return;
    }
    memory_map()
        .lock()
        .unwrap()
        .insert(key.clone(), val.clone());
    let mut map = load_disk_map(session_dir);
    map.insert(key, val);
    save_disk_map(session_dir, &map);
}

/// Record a rename only when `current_path` differs from the torrent's original file name;
/// otherwise remove any stale entry so unchanged torrents never write to `renames.json`.
pub fn sync_renamed_file(session_dir: &Path, hash: &str, torrent: &[u8], current_path: &Path) {
    if let Some(orig) = original_single_file_path(torrent)
        && orig == current_path
    {
        remove_renamed_file(session_dir, hash);
        return;
    }
    set_renamed_file(session_dir, hash, &current_path.to_string_lossy());
}

/// Remove a custom file name mapping when a torrent is forgotten.
pub fn remove_renamed_file(session_dir: &Path, hash: &str) {
    let key = hash.trim().to_ascii_lowercase();
    memory_map().lock().unwrap().remove(&key);
    let mut map = load_disk_map(session_dir);
    if map.remove(&key).is_some() {
        save_disk_map(session_dir, &map);
    }
    memory_files().lock().unwrap().remove(&key);
    let mut files = load_files_map(session_dir);
    if files.remove(&key).is_some() {
        let _ = save_files_map(session_dir, &files);
    }
}

/// Clear the in-memory cache (used by tests to verify disk reload from `renames.json`).
pub fn clear_memory_for_test() {
    memory_map().lock().unwrap().clear();
    memory_files().lock().unwrap().clear();
}

/// Look up the custom relative file path for `hash`, if any.
pub fn get_renamed_file(session_dir: &Path, hash: &str) -> Option<PathBuf> {
    let key = hash.trim().to_ascii_lowercase();
    if let Some(val) = memory_map().lock().unwrap().get(&key).cloned() {
        return Some(PathBuf::from(val));
    }
    let map = load_disk_map(session_dir);
    if let Some(val) = map.get(&key).cloned() {
        memory_map().lock().unwrap().insert(key, val.clone());
        return Some(PathBuf::from(val));
    }
    None
}

/// Apply the renamed path to `FileEntry` list for single-file torrents.
pub fn apply_to_entries(session_dir: &Path, hash: &str, entries: &mut [crate::FileEntry]) {
    apply_files(&renamed_files_in(session_dir, hash), entries);
    if entries.iter().filter(|f| !f.padding).count() != 1 {
        return;
    }
    let Some(renamed) = get_renamed_file(session_dir, hash) else {
        return;
    };
    if let Some(entry) = entries.iter_mut().find(|f| !f.padding) {
        entry.path = renamed;
    }
}

/// Apply the renamed path from the in-memory map (used by `files_from_bytes`).
pub fn apply_from_memory(hash: &str, entries: &mut [crate::FileEntry]) {
    apply_files(&renamed_files(hash), entries);
    if entries.iter().filter(|f| !f.padding).count() != 1 {
        return;
    }
    let key = hash.trim().to_ascii_lowercase();
    let Some(val) = memory_map().lock().unwrap().get(&key).cloned() else {
        return;
    };
    if let Some(entry) = entries.iter_mut().find(|f| !f.padding) {
        entry.path = PathBuf::from(val);
    }
}

/// The files renamed inside torrent `hash`, at their new paths (a torrent of several files).
fn apply_files(files: &FileRenames, entries: &mut [crate::FileEntry]) {
    if files.is_empty() || entries.iter().filter(|f| !f.padding).count() < 2 {
        return;
    }
    for (i, p) in files {
        if let Some(e) = entries.get_mut(*i).filter(|e| !e.padding) {
            e.path = p.clone();
        }
    }
}

#[derive(Clone)]
pub struct RenameStorageFactory {
    session_dir: PathBuf,
    guarded: bool,
    open_files: &'static OpenFiles,
}

/// `open_files`: the budget of open file handles the torrents' files count in.
pub fn storage_factory(
    session_dir: PathBuf,
    guarded: bool,
    open_files: &'static OpenFiles,
) -> BoxStorageFactory {
    RenameStorageFactory {
        session_dir,
        guarded,
        open_files,
    }
    .boxed()
}

impl StorageFactory for RenameStorageFactory {
    type Storage = RenameStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<Self::Storage> {
        let hash = shared.info_hash.as_string();
        let custom = get_renamed_file(&self.session_dir, &hash);
        let inner: Box<dyn TorrentStorage> = if self.guarded {
            Box::new(crate::authorized_storage::Storage::new(
                self.session_dir.clone(),
                hash,
                self.open_files,
            ))
        } else {
            Box::new(
                FilesystemStorageFactory::with_open_files(self.open_files)
                    .create(shared, metadata)?,
            )
        };
        let files = renamed_files_in(&self.session_dir, &shared.info_hash.as_string());
        Ok(RenameStorage {
            inner,
            custom,
            files,
        })
    }

    fn is_type_id(&self, type_id: TypeId) -> bool {
        FilesystemStorageFactory::default().is_type_id(type_id)
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub struct RenameStorage {
    inner: Box<dyn TorrentStorage>,
    custom: Option<PathBuf>,
    /// Files renamed inside a torrent of several files, by index (#2738).
    files: FileRenames,
}

impl TorrentStorage for RenameStorage {
    fn init(
        &mut self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        if let Some(ref renamed) = self.custom
            && metadata
                .file_infos
                .iter()
                .filter(|f| !f.attrs.padding)
                .count()
                == 1
        {
            let mut file_infos = metadata.file_infos.clone();
            if let Some(fi) = file_infos.iter_mut().find(|f| !f.attrs.padding) {
                fi.relative_filename = renamed.clone();
            }
            let modified = TorrentMetadata {
                info: metadata.info.clone(),
                torrent_bytes: metadata.torrent_bytes.clone(),
                info_bytes: metadata.info_bytes.clone(),
                file_infos,
            };
            return self.inner.init(shared, &modified);
        }
        let real = metadata
            .file_infos
            .iter()
            .filter(|f| !f.attrs.padding)
            .count();
        if !self.files.is_empty() && real > 1 {
            let mut file_infos = metadata.file_infos.clone();
            for (i, p) in &self.files {
                if let Some(fi) = file_infos.get_mut(*i).filter(|f| !f.attrs.padding) {
                    fi.relative_filename = p.clone();
                }
            }
            let modified = TorrentMetadata {
                info: metadata.info.clone(),
                torrent_bytes: metadata.torrent_bytes.clone(),
                info_bytes: metadata.info_bytes.clone(),
                file_infos,
            };
            return self.inner.init(shared, &modified);
        }
        self.inner.init(shared, metadata)
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        self.inner.pread_exact(file_id, offset, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        self.inner.pwrite_all(file_id, offset, buf)
    }

    fn pwrite_all_vectored(
        &self,
        file_id: usize,
        offset: u64,
        bufs: [IoSlice<'_>; 2],
    ) -> anyhow::Result<usize> {
        self.inner.pwrite_all_vectored(file_id, offset, bufs)
    }

    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
        if let Some(ref renamed) = self.custom {
            return self.inner.remove_file(file_id, renamed);
        }
        if let Some(renamed) = self.files.get(&file_id) {
            return self.inner.remove_file(file_id, renamed);
        }
        self.inner.remove_file(file_id, filename)
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        self.inner.remove_directory_if_empty(path)
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        self.inner.ensure_file_length(file_id, length)
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(RenameStorage {
            inner: self.inner.take()?,
            custom: self.custom.clone(),
            files: self.files.clone(),
        }))
    }

    // librqbit gives these a default that does nothing: not forwarded, a paused torrent would
    // keep its files open, and a finished one a handle that can write.
    fn close_files(&self) -> anyhow::Result<()> {
        self.inner.close_files()
    }

    fn on_file_completed(&self, file_id: usize) -> anyhow::Result<()> {
        self.inner.on_file_completed(file_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What reached the storage the rename wrapper wraps.
    #[derive(Default)]
    struct Probe {
        calls: std::sync::Arc<Mutex<Vec<String>>>,
    }

    impl TorrentStorage for Probe {
        fn init(&mut self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> anyhow::Result<()> {
            Ok(())
        }
        fn pread_exact(&self, _: usize, _: u64, _: &mut [u8]) -> anyhow::Result<()> {
            Ok(())
        }
        fn pwrite_all(&self, _: usize, _: u64, _: &[u8]) -> anyhow::Result<()> {
            Ok(())
        }
        fn remove_file(&self, _: usize, _: &Path) -> anyhow::Result<()> {
            Ok(())
        }
        fn remove_directory_if_empty(&self, _: &Path) -> anyhow::Result<()> {
            Ok(())
        }
        fn ensure_file_length(&self, _: usize, _: u64) -> anyhow::Result<()> {
            Ok(())
        }
        fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
            anyhow::bail!("not used")
        }
        fn close_files(&self) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push("close_files".into());
            Ok(())
        }
        fn on_file_completed(&self, file_id: usize) -> anyhow::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("on_file_completed({file_id})"));
            Ok(())
        }
    }

    /// The hooks librqbit gives a default reach the storage underneath: a wrapper that ate
    /// them would keep a paused torrent's files open.
    #[test]
    fn the_wrapper_passes_on_what_has_a_default() {
        let probe = Probe::default();
        let calls = probe.calls.clone();
        let storage = RenameStorage {
            inner: Box::new(probe),
            custom: None,
            files: FileRenames::new(),
        };
        storage.close_files().unwrap();
        storage.on_file_completed(2).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["close_files".to_owned(), "on_file_completed(2)".to_owned()]
        );
    }

    fn entries(paths: &[&str]) -> Vec<crate::FileEntry> {
        paths
            .iter()
            .map(|p| crate::FileEntry {
                path: p.split('/').collect(),
                size: 1,
                padding: false,
            })
            .collect()
    }

    /// Renaming a file moves that file alone; a folder, every file in it; the same name moves
    /// nothing.
    #[test]
    fn a_rename_moves_the_file_or_everything_in_the_folder() {
        let files = entries(&["Season 1/e01.mkv", "Season 1/subs/e01.srt", "notes.txt"]);
        let p = plan(&files, 0, 1, "Pilot.mkv").unwrap();
        assert_eq!(p.from, PathBuf::from("Season 1").join("e01.mkv"));
        assert_eq!(p.to, PathBuf::from("Season 1").join("Pilot.mkv"));
        assert_eq!(
            p.moved,
            vec![(0, PathBuf::from("Season 1").join("Pilot.mkv"))]
        );

        let p = plan(&files, 1, 0, "Season One").unwrap();
        assert_eq!(p.from, PathBuf::from("Season 1"));
        assert_eq!(p.to, PathBuf::from("Season One"));
        assert_eq!(
            p.moved,
            vec![
                (0, PathBuf::from("Season One").join("e01.mkv")),
                (1, PathBuf::from("Season One").join("subs").join("e01.srt")),
            ]
        );

        let p = plan(&files, 1, 1, "subs").unwrap();
        assert!(p.moved.is_empty(), "the same name moves nothing");
        // Spaces around the name typed don't count.
        let p = plan(&files, 2, 0, "  read me.txt ").unwrap();
        assert_eq!(p.moved, vec![(2, PathBuf::from("read me.txt"))]);
    }

    /// Only one plain name is taken, never one another file or folder already has, and never a
    /// rename of a torrent of one file (its name is the download's).
    #[test]
    fn a_rename_takes_only_a_free_plain_name() {
        let files = entries(&["Season 1/e01.mkv", "Season 1/e02.mkv", "extra"]);
        for bad in ["", "..", ".", "a/b", "a\\b", "x:y", "name.", "q?"] {
            assert!(
                matches!(plan(&files, 0, 1, bad), Err(PlanError::BadName(_))),
                "{bad:?} was taken"
            );
        }
        assert_eq!(
            plan(&files, 0, 1, "e02.mkv"),
            Err(PlanError::Taken("Season 1/e02.mkv".into()))
        );
        // A folder named as a file that is there, and a file named as a folder.
        assert!(matches!(
            plan(&files, 0, 0, "extra"),
            Err(PlanError::Taken(_))
        ));
        assert!(matches!(
            plan(&files, 2, 0, "Season 1"),
            Err(PlanError::Taken(_))
        ));
        if cfg!(any(windows, target_os = "macos")) {
            assert!(matches!(
                plan(&files, 0, 1, "E02.MKV"),
                Err(PlanError::Taken(_))
            ));
        }
        assert_eq!(plan(&files, 9, 0, "x"), Err(PlanError::NoSuchEntry));
        assert_eq!(plan(&files, 0, 2, "x"), Err(PlanError::NoSuchEntry));
        assert_eq!(
            plan(&entries(&["only.bin"]), 0, 0, "x"),
            Err(PlanError::SingleFile)
        );
    }

    /// Renamed files are kept on disk, read back when memory lost them, listed at their new
    /// paths, and taken back off when renamed to their names in the torrent.
    #[test]
    fn renamed_files_are_kept_and_undone() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "5555555555555555555555555555555555555555";
        let original = vec![PathBuf::from("a/x.bin"), PathBuf::from("b.bin")];
        set_renamed_files(
            dir.path(),
            hash,
            &[(0, PathBuf::from("c/x.bin"))],
            &original,
        )
        .unwrap();
        assert!(dir.path().join(FILES_FILE).exists());
        memory_files().lock().unwrap().remove(hash);
        let got = renamed_files_in(dir.path(), hash);
        assert_eq!(got.get(&0), Some(&PathBuf::from("c/x.bin")));
        let mut list = entries(&["a/x.bin", "b.bin"]);
        apply_from_memory(hash, &mut list);
        assert_eq!(list[0].path, PathBuf::from("c/x.bin"));
        assert_eq!(list[1].path, PathBuf::from("b.bin"));
        // A path out of the folder is never kept.
        assert!(
            set_renamed_files(
                dir.path(),
                hash,
                &[(1, PathBuf::from("../b.bin"))],
                &original
            )
            .is_err()
        );
        // Back to its own name: no longer renamed, and the file goes once none is.
        set_renamed_files(
            dir.path(),
            hash,
            &[(0, PathBuf::from("a/x.bin"))],
            &original,
        )
        .unwrap();
        assert!(renamed_files(hash).is_empty());
        assert!(!dir.path().join(FILES_FILE).exists());
    }

    #[test]
    fn rename_persistence_and_storage_type_id() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        set_renamed_file(dir.path(), hash, "RenamedVideo.mp4");
        assert_eq!(
            get_renamed_file(dir.path(), hash),
            Some(PathBuf::from("RenamedVideo.mp4"))
        );

        let mut entries = vec![crate::FileEntry {
            path: PathBuf::from("Original.mkv"),
            size: 100,
            padding: false,
        }];
        apply_to_entries(dir.path(), hash, &mut entries);
        assert_eq!(entries[0].path, PathBuf::from("RenamedVideo.mp4"));

        let factory = storage_factory(
            dir.path().to_path_buf(),
            false,
            librqbit::storage::filesystem::open_files::global(),
        );
        assert!(factory.is_type_id(TypeId::of::<FilesystemStorageFactory>()));

        remove_renamed_file(dir.path(), hash);
        assert_eq!(get_renamed_file(dir.path(), hash), None);
        assert!(!dir.path().join(RENAMES_FILE).exists());
    }

    #[test]
    fn loading_renames_json_rejects_absolute_paths_and_dot_dot() {
        let dir = tempfile::tempdir().unwrap();
        let bad_abs = "1111111111111111111111111111111111111111";
        let bad_win = "2222222222222222222222222222222222222222";
        let bad_rel = "3333333333333333333333333333333333333333";
        let good = "4444444444444444444444444444444444444444";
        let raw = serde_json::json!({
            bad_abs: "/etc/passwd",
            bad_win: r"C:\Windows\System32\cmd.exe",
            bad_rel: "../escape.mkv",
            good: "SafeName.mkv",
        });
        std::fs::write(dir.path().join(RENAMES_FILE), raw.to_string()).unwrap();
        clear_memory_for_test();

        assert_eq!(get_renamed_file(dir.path(), bad_abs), None);
        assert_eq!(get_renamed_file(dir.path(), bad_win), None);
        assert_eq!(get_renamed_file(dir.path(), bad_rel), None);
        assert_eq!(
            get_renamed_file(dir.path(), good),
            Some(PathBuf::from("SafeName.mkv"))
        );
    }
}
