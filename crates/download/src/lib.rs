//! Downloads: torrents and files from the web, behind one list of tasks.
//!
//! [`Downloader::start`] opens the list kept in a folder and goes on with what
//! was running. Its methods may wait for the disk or the network, so call them
//! on a thread of their own; [`Downloader::tasks`] never waits.
//!
//! The work is done by Mister Download Manager's engines (`vendor/mdm`). A
//! finished torrent leaves the session at once: nothing is uploaded after a
//! download, as in v3.

mod access;
mod http;
mod session;

use anyhow::{Context, anyhow};
use http::Http;
use mdm_engine::limiter::Limiter;
use mdm_torrent::{Config, Phase, Source as Torrent, TorrentError, Torrents, trackers};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;

/// How often finished tasks are taken out of the session.
const TICK: Duration = Duration::from_millis(500);

/// How often it is noted how the files of a running torrent are. After a crash
/// it tells what something else wrote from what the torrent did.
const NOTED: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Writing here needs rights the program doesn't have. It can be tried
    /// again once it may.
    #[error("no permission to write to {}", .0.display())]
    AccessDenied(PathBuf),
    #[error("can't write to {}: {}", .0.display(), .1)]
    NotWritable(PathBuf, io::Error),
    #[error("not a usable .torrent file: {0}")]
    BadTorrent(String),
    #[error("not a web address")]
    NotAnAddress,
    #[error("there is no such download")]
    NoTask,
    /// Something else wrote this task's files since it stopped. Going on would
    /// undo that: only [`Downloader::overwrite`] does.
    #[error("the files were changed by another program")]
    Changed(u64),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// In bytes a second; `None` is no limit. Torrents take no limit below 16 KiB/s
/// (one block of a torrent): less is raised to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub download: Option<u64>,
    pub upload: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Where the list and the torrents' progress are kept.
    pub state: PathBuf,
    /// For tasks added without a folder of their own.
    pub folder: PathBuf,
    pub limits: Limits,
    /// Whether a torrent of this name stays paused at the start, whatever it was
    /// before: another program may be writing the same file.
    pub hold: Option<fn(&str) -> bool>,
    /// What web servers are told of who asks.
    pub user_agent: String,
    /// Stays on this computer: no trackers, no peers, web seeds on loopback
    /// only. For tests.
    pub offline: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Live,
    /// What is on disk already is compared with the torrent.
    Checking,
    Paused,
    Error,
    Finished,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: u64,
    pub name: String,
    pub status: Status,
    /// 0 until it is known.
    pub total_bytes: u64,
    /// While checking: the bytes looked at.
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    /// A second.
    pub download_speed: u64,
    pub upload_speed: u64,
    /// 0 to 1.
    pub progress: f64,
    pub num_peers: usize,
    pub output_folder: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// All tasks together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub download_speed: u64,
    pub upload_speed: u64,
    pub num_active: usize,
    /// Paused or checking.
    pub num_waiting: usize,
}

impl Stats {
    pub fn of(tasks: &[Task]) -> Self {
        let mut stats = Self::default();
        for task in tasks {
            stats.download_speed += task.download_speed;
            stats.upload_speed += task.upload_speed;
            match task.status {
                Status::Live => stats.num_active += 1,
                Status::Paused | Status::Checking => stats.num_waiting += 1,
                Status::Error | Status::Finished => {}
            }
        }
        stats
    }
}

impl List {
    fn add(&mut self, name: String, folder: PathBuf, total: u64, source: Source, paused: bool) -> Record {
        self.next_id += 1;
        let id = self.next_id;
        // A finished download of the same is history now.
        self.tasks.retain(|old| !old.finished || old.source != source);
        let (finished, left) = (false, None);
        let record = Record { id, name, folder, source, paused, finished, total, done: 0, uploaded: 0, left };
        self.tasks.push(record.clone());
        record
    }
}

/// `tasks.json`.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct List {
    next_id: u64,
    /// The v3 app's downloads were taken over.
    v3_imported: bool,
    tasks: Vec<Record>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    id: u64,
    name: String,
    folder: PathBuf,
    source: Source,
    /// What the user wants. The session only follows once a check is through.
    paused: bool,
    finished: bool,
    total: u64,
    /// As last seen, for what isn't running.
    done: u64,
    uploaded: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    left: Option<Left>,
}

/// How a torrent's files were when they were last looked at. Should they be
/// otherwise later, something else wrote them.
#[derive(Clone, Serialize, Deserialize)]
struct Left {
    /// In seconds since 1970.
    at: u64,
    during: During,
    /// In the torrent's order.
    files: Vec<Option<Seen>>,
    /// Some were away, and may be back: what is there has to be read again.
    gone: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum During {
    /// Nothing is written, but at its end every file gets its length.
    Check,
    /// It went on writing for up to [`NOTED`] more.
    Download,
    Rest,
}

/// A file that is there.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    bytes: u64,
    /// In seconds since 1970, by the clock of whatever wrote it.
    written: u64,
}

impl Seen {
    fn of(path: &Path) -> Option<Self> {
        let file = std::fs::metadata(path).ok()?;
        Some(Self { bytes: file.len(), written: file.modified().map_or(0, seconds) })
    }
}

/// What became of a torrent's files since [`Left`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Since {
    Same,
    /// Some are gone; the others are as they were.
    Gone,
    /// Going on would undo what something else did.
    Foreign,
}

impl Left {
    /// The system may date a write a little late.
    const LATE: u64 = 5;

    fn now(torrent: &[u8], folder: &Path, during: During) -> Self {
        let files = files_in(torrent, folder).iter().map(|(path, _)| Seen::of(path)).collect();
        Self { at: seconds(SystemTime::now()), during, files, gone: false }
    }

    /// One that is away now, with its disk perhaps, is remembered as it was.
    fn after(mut self, before: Option<&Self>) -> Self {
        let Some(before) = before else { return self };
        self.gone = before.gone && self.during == During::Rest;
        for (file, before) in self.files.iter_mut().zip(&before.files) {
            if file.is_none() && before.is_some() {
                (*file, self.gone) = (*before, true);
            }
        }
        if self.gone {
            // The time of what is remembered: it was written for a while after.
            self.at = before.at;
        }
        self
    }

    fn since(left: Option<&Self>, torrent: &[u8], folder: &Path) -> Since {
        let mut since = if left.is_some_and(|left| left.gone) { Since::Gone } else { Since::Same };
        for (i, (path, size)) in files_in(torrent, folder).into_iter().enumerate() {
            let before = left.and_then(|left| left.files.get(i).copied().flatten());
            match Seen::of(&path) {
                None if before.is_some() => since = Since::Gone,
                None => {}
                Some(now) if left.map_or(now.bytes == size, |left| left.is_own(before, now, size)) => {}
                Some(_) => return Since::Foreign,
            }
        }
        since
    }

    /// Whether the torrent itself brought a file of `size` from `before` to `now`.
    fn is_own(&self, before: Option<Seen>, now: Seen, size: u64) -> bool {
        // Its length is all that a check changes.
        let sized = before.is_some_and(|before| before.bytes != size) && now.bytes == size;
        let same = before
            .is_some_and(|before| before.bytes == now.bytes && before.written.abs_diff(now.written) <= Self::LATE);
        let late = before.map_or(0, |before| before.written).max(self.at) + NOTED.as_secs() + Self::LATE;
        // Empty: it was made, and there was no room for more.
        let downloaded = (now.bytes == size || now.bytes == 0) && now.written <= late;
        same || sized || ((self.during == During::Download || self.gone) && downloaded)
    }
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Source {
    Torrent { hash: String },
    Web { url: String },
}

/// Whether there is something to go on with, so that the engine is needed from
/// the start: the list has tasks, or v3 left some. Only reads.
pub fn is_waiting(state: &Path, v3: Option<&Path>) -> bool {
    let list = std::fs::read(state.join("tasks.json")).ok();
    let list = list.map(|json| serde_json::from_slice::<List>(&json));
    match list {
        // Damaged: starting puts it right.
        Some(Err(_)) => true,
        Some(Ok(list)) if list.tasks.iter().any(|record| !record.finished) => true,
        Some(Ok(list)) if list.v3_imported => false,
        _ => v3.is_some_and(|folder| !session::read(&folder.join("rqbit-session")).is_empty()),
    }
}

pub struct Downloader {
    inner: Arc<Inner>,
    stopped: AtomicBool,
    /// `None` only while it is dropped.
    runtime: Option<Runtime>,
}

struct Inner {
    options: Options,
    torrents: Torrents,
    list: Mutex<List>,
    /// Only one writes the list at a time, or an older one may come last.
    saving: Mutex<()>,
    web: Mutex<HashMap<u64, Http>>,
    /// What [`Options::hold`] kept from going on.
    held: bool,
    /// What another program's changes kept from going on.
    changed: bool,
    /// Shared by all web files.
    web_limit: Arc<Limiter>,
}

impl Downloader {
    /// Opens the list in `options.state` and continues what was not paused.
    pub fn start(options: Options) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("downloads")
            .enable_all()
            .build()
            .context("starting the download threads")?;
        let inner = Arc::new(runtime.block_on(Inner::start(options))?);
        let weak = Arc::downgrade(&inner);
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(TICK).await;
                let Some(inner) = weak.upgrade() else { return };
                inner.retire_finished().await;
                inner.note_files();
            }
        });
        Ok(Self { inner, stopped: AtomicBool::new(false), runtime: Some(runtime) })
    }

    fn wait<T>(&self, work: impl Future<Output = T>) -> T {
        self.runtime.as_ref().expect("runs until it is dropped").block_on(work)
    }

    /// Whether [`Options::hold`] kept one from going on at the start.
    pub fn held(&self) -> bool {
        self.inner.held
    }

    /// Whether one that ran before stays paused since the start, because another
    /// program wrote its files.
    pub fn changed(&self) -> bool {
        self.inner.changed
    }

    /// Every task, in the order they were added. Never waits.
    pub fn tasks(&self) -> Vec<Task> {
        self.inner.tasks()
    }

    /// Downloads a torrent's files into `folder`, or the default folder (there
    /// several files get a folder of their own). `more_trackers` are asked
    /// besides the torrent's own. A torrent already in the list stays as it is.
    pub fn add_torrent(&self, torrent: &[u8], folder: Option<&Path>, more_trackers: &[String]) -> Result<u64> {
        self.wait(self.inner.add_torrent(torrent, folder, more_trackers, false))
    }

    /// Downloads one file from a web address as `folder/name`, replacing a file
    /// of that name when it is complete.
    pub fn add_file(&self, url: &str, folder: Option<&Path>, name: &str) -> Result<u64> {
        self.wait(async { self.inner.add_file(url, folder, name) })
    }

    pub fn pause(&self, id: u64) -> Result<()> {
        self.wait(self.inner.pause(id))
    }

    /// Goes on with a paused task, or tries a failed one again.
    /// [`Error::Changed`] if something else wrote its files meanwhile.
    pub fn resume(&self, id: u64) -> Result<()> {
        self.wait(self.inner.clone().resume(id, false))
    }

    /// [`Downloader::resume`], whatever something else wrote: that is replaced.
    pub fn overwrite(&self, id: u64) -> Result<()> {
        self.wait(self.inner.clone().resume(id, true))
    }

    /// Every task that runs. The first error is returned once all were tried.
    pub fn pause_all(&self) -> Result<()> {
        self.each(&[Status::Live, Status::Checking], |id| self.pause(id))
    }

    /// Every paused task; those that failed stay as they are.
    pub fn resume_all(&self) -> Result<()> {
        self.each(&[Status::Paused, Status::Checking], |id| self.resume(id))
    }

    fn each(&self, which: &[Status], act: impl Fn(u64) -> Result<()>) -> Result<()> {
        let tasks = self.tasks().into_iter().filter(|task| which.contains(&task.status));
        let results: Vec<_> = tasks.map(|task| act(task.id)).collect();
        results.into_iter().collect()
    }

    /// Takes a task off the list. `delete_files` removes what was downloaded of
    /// an unfinished one; a finished task's files always stay, and those that
    /// something else changed before this start.
    pub fn remove(&self, id: u64, delete_files: bool) -> Result<()> {
        self.wait(self.inner.remove(id, delete_files))
    }

    /// Takes effect at once.
    pub fn set_limits(&self, limits: Limits) {
        self.inner.set_limits(limits);
    }

    /// Ends all work and saves where every task is; they go on at the next
    /// start. Takes a second or two. Dropping it does the same.
    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.wait(self.inner.stop());
        }
    }

    /// Takes over the unfinished downloads of the v3 app once, paused: that app
    /// may still be running. `folder` is its `downloader` folder, which is only
    /// read. Returns how many there were. What is there of their files is checked
    /// when the user resumes them, not downloaded again.
    pub fn import_v3(&self, folder: &Path) -> Result<usize> {
        self.wait(self.inner.import_v3(folder))
    }
}

impl Drop for Downloader {
    fn drop(&mut self) {
        self.stop();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

impl Inner {
    async fn start(options: Options) -> Result<Self> {
        let offline = options.offline;
        let config = Config {
            // Only for the app whose storage hands out file handles itself.
            require_authorization: false,
            offline,
            local_web_seeds: offline,
            upnp: !offline,
            dht: !offline,
            lsd: !offline,
            ..Config::new(options.state.clone())
        };
        let mut list = read_list(&options.state.join("tasks.json"))?;
        let session = options.state.join("session");
        let (mut held, mut changed) = (false, false);
        let (mut stopped, mut going, mut aside) = (Vec::new(), Vec::new(), Vec::new());
        for entry in session::read(&session) {
            let Ok(hash) = mdm_torrent::info_hash_of(&entry.torrent) else { continue };
            let source = Source::Torrent { hash: hash.clone() };
            let record = list.tasks.iter_mut().find(|record| record.source == source);
            let is_new = record.is_none();
            let paused = record.as_ref().map_or(entry.paused, |record| record.paused);
            let name = record.as_ref().map(|record| record.name.clone()).or_else(|| first_name(&entry.torrent));
            let name = name.unwrap_or_else(|| hash.clone());
            let left = record.as_ref().and_then(|record| record.left.as_ref());
            let since = Left::since(left, &entry.torrent, &entry.folder);
            let busy = options.hold.is_some_and(|hold| hold(&name));
            held |= busy && !paused;
            changed |= since == Since::Foreign && !paused;
            // The program or the computer stopped at once: the note of its pieces may
            // be ahead of what reached the disk, and librqbit only tries a few.
            if since == Since::Gone || left.is_some_and(|left| left.during != During::Rest) {
                session::forget_pieces(&session, &hash);
            }
            // What something else put there, or is at work on, the session must
            // not even see: after a check it sets its length. And where files are
            // gone, it would take them for empty also when they are back.
            let checks = is_resized(&entry.torrent, &entry.folder) || !session::has_pieces(&session, &hash);
            let waits = paused || busy;
            let apart = since == Since::Foreign || (waits && (checks || since == Since::Gone));
            let paused = waits || apart;
            if let Some(record) = record {
                record.paused = paused;
            }
            if apart {
                let kept = keep_aside(&options.state, &hash, &entry.torrent, &entry.folder);
                kept.context("keeping a changed download paused")?;
                if is_new {
                    list.add(name, entry.folder, 0, source, true);
                }
                aside.push(hash);
                continue;
            }
            // Left over where it was taken in again.
            drop_aside(&options.state, &hash);
            if paused != entry.paused {
                if paused { &mut stopped } else { &mut going }.push(hash);
            }
        }
        adopt_aside(&options.state, &mut list);
        if !aside.is_empty() {
            write_list(&options.state, &list)?;
        }
        session::pause(&session, &stopped, true).context("keeping downloads paused")?;
        session::pause(&session, &going, false).context("going on with downloads")?;
        session::take_out(&session, &aside).context("keeping changed downloads paused")?;
        let torrents = Torrents::start(config).await.context("starting the torrent session")?;
        let inner = Self {
            torrents,
            list: Mutex::new(list),
            saving: Mutex::default(),
            web: Mutex::default(),
            held,
            changed,
            web_limit: Arc::new(Limiter::new(options.limits.download)),
            options,
        };
        inner.set_limits(inner.options.limits);
        inner.adopt_unlisted();
        let records = inner.list.lock().tasks.clone();
        for record in &records {
            if matches!(record.source, Source::Web { .. }) && !record.paused && !record.finished {
                // It fails with its reason if it can't write there any more.
                inner.start_file(record)?;
            }
        }
        Ok(inner)
    }

    /// Torrents of the session that the list lost (it was damaged) are listed
    /// again: nothing may run unseen.
    fn adopt_unlisted(&self) {
        let running: HashSet<String> = self.torrents.hashes().into_iter().collect();
        for saved in session::read(&self.session_folder()) {
            let Ok(hash) = mdm_torrent::info_hash_of(&saved.torrent) else { continue };
            if running.contains(&hash) && self.find(&hash).is_none() {
                let name = first_name(&saved.torrent).unwrap_or_else(|| hash.clone());
                self.list(name, saved.folder, 0, Source::Torrent { hash }, saved.paused);
            }
        }
        self.save_or_warn();
    }

    fn session_folder(&self) -> PathBuf {
        self.options.state.join("session")
    }

    fn save(&self) -> Result<()> {
        let _alone = self.saving.lock();
        // Cloned: `tasks` never waits for the disk.
        let list = self.list.lock().clone();
        write_list(&self.options.state, &list)
    }

    fn save_or_warn(&self) {
        if let Err(error) = self.save() {
            tracing::warn!("{error:#}");
        }
    }

    /// A new entry of the list.
    fn list(&self, name: String, folder: PathBuf, total: u64, source: Source, paused: bool) -> Record {
        self.list.lock().add(name, folder, total, source, paused)
    }

    fn unlist(&self, id: u64) {
        self.list.lock().tasks.retain(|record| record.id != id);
        self.save_or_warn();
    }

    fn change(&self, id: u64, change: impl FnOnce(&mut Record)) {
        if let Some(record) = self.list.lock().tasks.iter_mut().find(|record| record.id == id) {
            change(record);
        }
        self.save_or_warn();
    }

    fn record(&self, id: u64) -> Result<Record> {
        let list = self.list.lock();
        list.tasks.iter().find(|record| record.id == id).cloned().ok_or(Error::NoTask)
    }

    /// The unfinished task of a torrent.
    fn find(&self, hash: &str) -> Option<u64> {
        let list = self.list.lock();
        let same = |record: &&Record| {
            !record.finished && matches!(&record.source, Source::Torrent { hash: own } if own == hash)
        };
        list.tasks.iter().find(same).map(|record| record.id)
    }

    fn set_limits(&self, limits: Limits) {
        self.torrents.set_download_limit(limits.download);
        self.torrents.set_upload_limit(limits.upload);
        self.web_limit.set(limits.download);
    }

    fn tasks(&self) -> Vec<Task> {
        let records = self.list.lock().tasks.clone();
        records.into_iter().map(|record| self.task(record)).collect()
    }

    fn task(&self, record: Record) -> Task {
        let mut task = Task {
            id: record.id,
            name: record.name,
            status: if record.finished { Status::Finished } else { Status::Paused },
            total_bytes: record.total,
            downloaded_bytes: record.done,
            uploaded_bytes: record.uploaded,
            download_speed: 0,
            upload_speed: 0,
            progress: 0.0,
            num_peers: 0,
            output_folder: record.folder,
            error: None,
        };
        if !record.finished {
            match &record.source {
                Source::Torrent { hash } => match self.torrents.seen(hash) {
                    Some(stats) => {
                        task.status = match stats.phase {
                            Phase::Checking => Status::Checking,
                            Phase::Downloading => Status::Live,
                            Phase::Paused => Status::Paused,
                            Phase::Error => Status::Error,
                            // Until the next tick takes it out.
                            Phase::Finished => Status::Finished,
                        };
                        task.total_bytes = stats.total;
                        let checked = stats.checked.filter(|_| task.status == Status::Checking);
                        task.downloaded_bytes = checked.unwrap_or(stats.done);
                        task.uploaded_bytes = stats.uploaded;
                        task.download_speed = stats.down_speed as u64;
                        task.upload_speed = stats.up_speed as u64;
                        task.num_peers = stats.peers_live;
                        task.error = stats.error;
                    }
                    None if aside_file(&self.options.state, hash).is_file() => {}
                    None => {
                        task.status = Status::Error;
                        task.error = Some("its saved progress is gone; add it again".into());
                    }
                },
                Source::Web { .. } => {
                    if let Some(http) = self.web.lock().get_mut(&record.id) {
                        let now = http.now();
                        task.status = now.status;
                        task.total_bytes = now.total.unwrap_or(record.total);
                        task.downloaded_bytes = now.done;
                        task.download_speed = now.speed;
                        task.error = now.error;
                    }
                }
            }
        }
        task.progress = match (task.status, task.total_bytes) {
            (Status::Finished, _) => 1.0,
            (_, 0) => 0.0,
            (_, total) => (task.downloaded_bytes as f64 / total as f64).min(1.0),
        };
        task
    }

    async fn add_torrent(
        &self,
        torrent: &[u8],
        folder: Option<&Path>,
        more_trackers: &[String],
        paused: bool,
    ) -> Result<u64> {
        let source = Torrent::File(torrent.to_vec());
        // Read from the bytes alone: nothing is waited for.
        let meta = self.torrents.metadata(&source, Duration::from_secs(1), None).await;
        let meta = meta.map_err(bad_torrent)?;
        if let Some(id) = self.find(&meta.info_hash) {
            return Ok(id);
        }
        let folder = match folder {
            Some(folder) => folder.to_path_buf(),
            None => meta.folder_in(&self.options.folder),
        };
        if !paused {
            access::check(&folder, meta.files.iter().filter(|file| !file.padding).map(|file| &*file.path))?;
        }
        // A private torrent's peers come from its own trackers only.
        let added = (!trackers::private(torrent)).then(|| trackers::add(torrent, more_trackers));
        let torrent = added.flatten().unwrap_or_else(|| torrent.to_vec());

        // Listed first: a crash in between leaves an entry without a torrent,
        // never a torrent nobody sees.
        let total = meta.total();
        let source = Source::Torrent { hash: meta.info_hash };
        let id = self.list(meta.name, folder.clone(), total, source, paused).id;
        let started = match self.save() {
            // The session would read all of it and then set its length, before the
            // user said to go on, and maybe under another program's hands.
            Ok(()) if paused && files_in(&torrent, &folder).iter().any(|(path, _)| path.exists()) => {
                let hash = mdm_torrent::info_hash_of(&torrent).map_err(bad_torrent)?;
                // Of another length it isn't what the torrent left.
                if !is_resized(&torrent, &folder) {
                    let left = Left::now(&torrent, &folder, During::Rest);
                    self.change(id, |record| record.left = Some(left));
                }
                keep_aside(&self.options.state, &hash, &torrent, &folder).map_err(Into::into)
            }
            Ok(()) => {
                let added = self.torrents.add(&torrent, &folder, None, Vec::new(), paused).await;
                added.map(drop).map_err(other)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = started {
            self.unlist(id);
            return Err(error);
        }
        self.leave(&self.record(id)?);
        Ok(id)
    }

    fn add_file(&self, url: &str, folder: Option<&Path>, name: &str) -> Result<u64> {
        let url = http::parse(url)?;
        mdm_torrent::check_single_name(name, false)
            .map_err(|error| anyhow!("{name:?} can't be a file's name: {}", error.why))?;
        let folder = folder.unwrap_or(&self.options.folder).to_path_buf();
        let file = folder.join(name);
        let same = |record: &Record| !record.finished && record.folder.join(&record.name) == file;
        if let Some(record) = self.list.lock().tasks.iter().find(|record| same(record)) {
            return Ok(record.id);
        }
        access::check(&folder, [Path::new(name)])?;
        let record = self.list(name.into(), folder, 0, Source::Web { url: url.into() }, false);
        if let Err(error) = self.save().and_then(|()| self.start_file(&record)) {
            self.unlist(record.id);
            return Err(error);
        }
        Ok(record.id)
    }

    fn start_file(&self, record: &Record) -> Result<()> {
        let Source::Web { url } = &record.source else { return Ok(()) };
        let file = record.folder.join(&record.name);
        let http = Http::start(http::parse(url)?, &file, record.done, self.web_limit.clone(), &self.options.user_agent);
        self.web.lock().insert(record.id, http);
        Ok(())
    }

    /// Stops a web file and notes how far it is.
    async fn stop_file(&self, id: u64) {
        let http = self.web.lock().remove(&id);
        if let Some(mut http) = http {
            let now = http.now();
            http.stop().await;
            self.change(id, |record| {
                record.done = now.done;
                record.total = now.total.unwrap_or(record.total);
            });
        }
    }

    async fn pause(&self, id: u64) -> Result<()> {
        let record = self.record(id)?;
        match &record.source {
            _ if record.finished => {}
            Source::Torrent { hash } => {
                self.change(id, |record| record.paused = true);
                let checks = self.during(&record) == Some(During::Check);
                let session = self.session_folder();
                if checks
                    && let Some(torrent) = session::torrent(&session, hash)
                    && (!session::has_pieces(&session, hash) || is_resized(&torrent, &record.folder))
                {
                    return self.stop_check(&record, hash, &torrent).await;
                }
                self.torrents.pause(hash).await.map_err(other)?;
                // A look at a few pieces, as at each start, changes nothing.
                if !checks || record.left.is_none() {
                    self.leave(&record);
                }
            }
            Source::Web { .. } => {
                self.change(id, |record| record.paused = true);
                self.stop_file(id).await;
            }
        }
        Ok(())
    }

    /// The session would read all of it first and then set the files' length, when
    /// another program may be at work on them. Going on starts from the beginning.
    async fn stop_check(&self, record: &Record, hash: &str, torrent: &[u8]) -> Result<()> {
        if record.left.is_none() {
            self.note(record, During::Check);
        }
        keep_aside(&self.options.state, hash, torrent, &record.folder).context("keeping the download paused")?;
        self.torrents.remove(hash, false).await.map_err(other)
    }

    /// What the torrent does now; `None` for one that isn't in the session.
    fn during(&self, record: &Record) -> Option<During> {
        let Source::Torrent { hash } = &record.source else { return None };
        Some(match self.torrents.seen(hash).filter(|_| !record.finished)?.phase {
            Phase::Checking => During::Check,
            Phase::Downloading => During::Download,
            _ => During::Rest,
        })
    }

    /// Notes how the files of a torrent are.
    fn leave(&self, record: &Record) {
        // Asked before the files are looked at: a check may end in between.
        if let Some(during) = self.during(record) {
            self.note(record, during);
        }
    }

    fn note(&self, record: &Record, during: During) {
        let Source::Torrent { hash } = &record.source else { return };
        let Some(torrent) = session::torrent(&self.session_folder(), hash) else { return };
        let left = Left::now(&torrent, &record.folder, during);
        let seen = self.torrents.seen(hash);
        self.change(record.id, |record| {
            record.left = Some(left.after(record.left.as_ref()));
            if let Some(stats) = seen {
                (record.total, record.done, record.uploaded) = (stats.total, stats.done, stats.uploaded);
            }
        });
    }

    /// Keeps up with what the torrents do to their files. What was noted of one
    /// at rest stays: it is what tells if something else writes them.
    fn note_files(&self) {
        let records = self.list.lock().tasks.clone();
        for record in &records {
            let Some(now) = self.during(record) else { continue };
            let is_due = record.left.as_ref().is_none_or(|left| match now {
                During::Check => false,
                During::Download => {
                    // One that is only now made is soon known.
                    let noted = if left.files.contains(&None) { NOTED / 10 } else { NOTED };
                    left.during != now || seconds(SystemTime::now()).abs_diff(left.at) >= noted.as_secs()
                }
                During::Rest => left.during != now,
            });
            if !is_due {
                continue;
            }
            let Source::Torrent { hash } = &record.source else { continue };
            let torrent = session::torrent(&self.session_folder(), hash).unwrap_or_default();
            // Changed while it was only read: that stays to be asked about.
            if now == During::Rest && Left::since(record.left.as_ref(), &torrent, &record.folder) == Since::Foreign {
                self.change(record.id, |record| record.left.iter_mut().for_each(|left| left.during = now));
            } else {
                self.note(record, now);
            }
        }
    }

    /// Goes on with one that was kept out of the session. All of it is read
    /// first.
    async fn take_in(&self, record: &Record, hash: &str, sure: bool) -> Result<()> {
        let aside = aside_file(&self.options.state, hash);
        let torrent = mdm_torrent::read_file(&aside).map_err(|_| Error::NoTask)?;
        check_access(&torrent, &record.folder)?;
        if !sure && Left::since(record.left.as_ref(), &torrent, &record.folder) == Since::Foreign {
            return Err(Error::Changed(record.id));
        }
        self.torrents.add(&torrent, &record.folder, None, Vec::new(), false).await.map_err(other)?;
        self.change(record.id, |record| record.paused = false);
        self.leave(record);
        drop_aside(&self.options.state, hash);
        Ok(())
    }

    async fn resume(self: Arc<Self>, id: u64, sure: bool) -> Result<()> {
        let record = self.record(id)?;
        if record.finished {
            return Ok(());
        }
        match &record.source {
            Source::Torrent { hash } => {
                let hash = hash.clone();
                let Some(stats) = self.torrents.seen(&hash) else {
                    return self.take_in(&record, &hash, sure).await;
                };
                if stats.phase == Phase::Downloading {
                    return Ok(());
                }
                let torrent = session::torrent(&self.session_folder(), &hash);
                let bytes = torrent.as_deref().unwrap_or_default();
                check_access(bytes, &record.folder)?;
                // Without a note its first check may still be to come.
                let since = record.left.as_ref().map(|left| Left::since(Some(left), bytes, &record.folder));
                if !sure && since == Some(Since::Foreign) {
                    return Err(Error::Changed(id));
                }
                let changed = since.map_or(stats.phase == Phase::Error, |since| since != Since::Same);
                if changed || stats.phase == Phase::Error {
                    // The session keeps a failed torrent as it is, and believes what
                    // it knew of one whose files were changed: put in anew.
                    let torrent = torrent.as_deref().context("the saved .torrent is gone; add it again")?;
                    self.torrents.readd(&hash, torrent, changed).await.map_err(other)?;
                }
                // What is there now is what the check will see.
                self.change(id, |record| record.paused = false);
                self.leave(&record);
                let inner = self.clone();
                let resume = async move {
                    let resumed = inner.torrents.resume(&hash).await;
                    // Paused again while this waited.
                    if inner.record(id).is_ok_and(|record| record.paused) {
                        inner.torrents.pause(&hash).await?;
                    }
                    resumed
                };
                if changed || matches!(stats.phase, Phase::Checking | Phase::Error) {
                    // It starts once the check is through, which takes minutes
                    // for a game archive.
                    tokio::spawn(async move {
                        if let Err(error) = resume.await {
                            tracing::warn!(id, %error, "download not resumed after its check");
                        }
                    });
                } else {
                    resume.await.map_err(other)?;
                }
            }
            Source::Web { .. } => {
                access::check(&record.folder, [Path::new(&record.name)])?;
                let stopped = self.web.lock().get_mut(&id).is_none_or(|http| http.now().status == Status::Error);
                if stopped {
                    self.stop_file(id).await;
                    self.change(id, |record| record.paused = false);
                    self.start_file(&self.record(id)?)?;
                }
            }
        }
        Ok(())
    }

    async fn remove(&self, id: u64, delete_files: bool) -> Result<()> {
        let record = self.record(id)?;
        match &record.source {
            _ if record.finished => {}
            Source::Torrent { hash } => {
                if self.torrents.has(hash) {
                    self.torrents.remove(hash, delete_files).await.map_err(other)?;
                } else if delete_files
                    && let Ok(torrent) = mdm_torrent::read_file(&aside_file(&self.options.state, hash))
                {
                    // Only what is still as it was left.
                    let own = record
                        .left
                        .as_ref()
                        .is_some_and(|left| Left::since(Some(left), &torrent, &record.folder) != Since::Foreign);
                    let files = files_in(&torrent, &record.folder).into_iter().filter(|_| own);
                    delete(files.map(|(path, _)| path))?;
                }
                drop_aside(&self.options.state, hash);
            }
            Source::Web { .. } => {
                self.stop_file(id).await;
                if delete_files {
                    delete(http::leftovers(&record.folder.join(&record.name)))?;
                }
            }
        }
        self.unlist(id);
        Ok(())
    }

    async fn retire_finished(&self) {
        let records = self.list.lock().tasks.clone();
        for record in records.into_iter().filter(|record| !record.finished) {
            let task = self.task(record.clone());
            if task.status != Status::Finished {
                continue;
            }
            match &record.source {
                Source::Torrent { hash } => {
                    if let Err(error) = self.torrents.remove(hash, false).await {
                        tracing::warn!(id = record.id, %error, "finished download still shared");
                        continue;
                    }
                }
                Source::Web { .. } => drop(self.web.lock().remove(&record.id)),
            }
            self.change(record.id, |record| {
                record.finished = true;
                record.total = task.total_bytes;
                record.done = task.downloaded_bytes;
                record.uploaded = task.uploaded_bytes;
            });
        }
    }

    async fn import_v3(&self, folder: &Path) -> Result<usize> {
        if self.list.lock().v3_imported {
            return Ok(0);
        }
        let mut count = 0;
        for saved in session::read(&folder.join("rqbit-session")) {
            match self.add_torrent(&saved.torrent, Some(&saved.folder), &saved.trackers, true).await {
                Ok(id) => {
                    count += 1;
                    // Shown until it is checked.
                    self.change(id, |record| record.done = (record.total as f64 * saved.done) as u64);
                }
                Err(error) => tracing::warn!(%error, "a v3 download was not taken over"),
            }
        }
        self.list.lock().v3_imported = true;
        self.save()?;
        Ok(count)
    }

    async fn stop(&self) {
        self.retire_finished().await;
        let running: Vec<u64> = self.web.lock().keys().copied().collect();
        for id in running {
            self.stop_file(id).await;
        }
        let records = self.list.lock().tasks.clone();
        // A check changes nothing until its end, so what was noted holds.
        let during = |record: &Record| {
            self.during(record)
                .filter(|now| *now == During::Download || (record.left.is_none() && *now == During::Check))
        };
        let running: Vec<_> = records.iter().filter_map(|record| Some((record, during(record)?))).collect();
        self.torrents.stop().await;
        for (record, during) in running {
            // Nothing writes any more.
            self.note(record, if during == During::Check { during } else { During::Rest });
        }
    }
}

/// A list that can't be understood is set aside; the torrents in the session
/// are listed again.
fn read_list(path: &Path) -> Result<List> {
    let json = match std::fs::read(path) {
        Ok(json) => json,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(List::default()),
        Err(error) => return Err(anyhow!(error).context("reading the download list").into()),
    };
    match serde_json::from_slice::<List>(&json) {
        Ok(mut list) => {
            // Shown until the program closes, as in v3.
            list.tasks.retain(|record| !record.finished);
            Ok(list)
        }
        Err(error) => {
            tracing::warn!(%error, "the download list is damaged");
            let aside = path.with_extension("json.broken");
            std::fs::rename(path, aside).context("setting the damaged download list aside")?;
            Ok(List::default())
        }
    }
}

fn delete(files: impl IntoIterator<Item = PathBuf>) -> Result<()> {
    for path in files {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(Error::NotWritable(path, error)),
            _ => {}
        }
    }
    Ok(())
}

/// Whether a file doesn't have the length the torrent gives it: the session
/// changes that as soon as it has the torrent, paused or not.
fn is_resized(torrent: &[u8], folder: &Path) -> bool {
    files_in(torrent, folder).iter().any(|(path, size)| Seen::of(path).is_some_and(|file| file.bytes != *size))
}

/// The `.torrent` of a task that waits outside the session, until the user
/// wants its files overwritten.
fn aside_file(state: &Path, hash: &str) -> PathBuf {
    state.join("aside").join(format!("{}.torrent", hash.to_ascii_lowercase()))
}

/// Beside it, where its files are: what a lost list is made again from.
fn aside_folder(state: &Path, hash: &str) -> PathBuf {
    aside_file(state, hash).with_extension("json")
}

fn keep_aside(state: &Path, hash: &str, torrent: &[u8], folder: &Path) -> Result<(), anyhow::Error> {
    std::fs::create_dir_all(state.join("aside"))?;
    write(&aside_folder(state, hash), &serde_json::to_vec(folder)?)?;
    Ok(write(&aside_file(state, hash), torrent)?)
}

fn drop_aside(state: &Path, hash: &str) {
    for path in [aside_file(state, hash), aside_folder(state, hash)] {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => tracing::warn!(%error, "{}", path.display()),
            _ => {}
        }
    }
}

/// Lists those again that wait outside the session and the list lost.
fn adopt_aside(state: &Path, list: &mut List) {
    let Ok(files) = std::fs::read_dir(state.join("aside")) else { return };
    for path in files.filter_map(|file| Some(file.ok()?.path())) {
        if path.extension().is_none_or(|extension| extension != "torrent") {
            continue;
        }
        let Ok(torrent) = mdm_torrent::read_file(&path) else { continue };
        let Ok(hash) = mdm_torrent::info_hash_of(&torrent) else { continue };
        let folder = std::fs::read(aside_folder(state, &hash)).ok();
        let Some(folder) = folder.and_then(|json| serde_json::from_slice(&json).ok()) else { continue };
        let name = first_name(&torrent).unwrap_or_else(|| hash.clone());
        let source = Source::Torrent { hash };
        if !list.tasks.iter().any(|record| record.source == source) {
            list.add(name, folder, 0, source, true);
        }
    }
}

/// Whole or not at all, also if the computer stops meanwhile.
fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    io::Write::write_all(&mut file, bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn write_list(state: &Path, list: &List) -> Result<()> {
    let json = serde_json::to_vec_pretty(list).context("writing the download list")?;
    Ok(write(&state.join("tasks.json"), &json).context("saving the download list")?)
}

fn check_access(torrent: &[u8], folder: &Path) -> Result<()> {
    let files = mdm_torrent::files_from_bytes(torrent).unwrap_or_default();
    access::check(folder, files.iter().filter(|file| !file.padding).map(|file| &*file.path))
}

/// A torrent's files, and how long each is when it is complete.
fn files_in(torrent: &[u8], folder: &Path) -> Vec<(PathBuf, u64)> {
    let files = mdm_torrent::files_from_bytes(torrent).unwrap_or_default();
    files.into_iter().filter(|file| !file.padding).map(|file| (folder.join(file.path), file.size)).collect()
}

/// The name of a torrent's first file or folder.
fn first_name(torrent: &[u8]) -> Option<String> {
    let files = mdm_torrent::files_from_bytes(torrent).ok()?;
    let first = files.into_iter().find(|file| !file.padding)?.path;
    Some(first.iter().next()?.to_string_lossy().into_owned())
}

fn bad_torrent(error: TorrentError) -> Error {
    match error {
        TorrentError::Engine(_) => other(error),
        _ => Error::BadTorrent(error.to_string()),
    }
}

fn other(error: TorrentError) -> Error {
    Error::Other(error.into())
}
