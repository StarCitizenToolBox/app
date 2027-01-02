//! Whole downloads from a server in this process. Nothing leaves loopback.

#![allow(clippy::unwrap_used)]

use sctoolbox_download::{Downloader, Error, Limits, Options, Stats, Status, Task, is_waiting};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PIECE: usize = 64 * 1024;

/// A web server over a folder: whole files and ranges.
struct Server {
    port: u16,
    /// Bytes sent in answers. Of long ones the client may not have taken all.
    sent: Arc<AtomicUsize>,
    /// Where the ranges asked for began.
    starts: Arc<Mutex<Vec<usize>>>,
}

impl Server {
    fn start(root: &Path) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(Mutex::default());
        let (root, counter, asked) = (root.to_path_buf(), sent.clone(), starts.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (root, counter, asked) = (root.clone(), counter.clone(), asked.clone());
                std::thread::spawn(move || serve(stream, &root, &counter, &asked));
            }
        });
        Self { port, sent, starts }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}/{path}", self.port)
    }

    fn sent(&self) -> usize {
        self.sent.load(Ordering::SeqCst)
    }
}

/// Requests of one connection, until either side closes it.
fn serve(mut stream: TcpStream, root: &Path, sent: &AtomicUsize, starts: &Mutex<Vec<usize>>) -> Option<()> {
    let mut lines = BufReader::new(stream.try_clone().ok()?).lines();
    loop {
        let request = lines.next()?.ok()?;
        let path = request.split(' ').nth(1)?.trim_start_matches('/').to_string();
        let mut range = None;
        loop {
            let line = lines.next()?.ok()?.to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            range = line.strip_prefix("range: bytes=").map(str::to_string).or(range);
        }
        let Ok(data) = std::fs::read(root.join(path)) else {
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").ok()?;
            continue;
        };
        let (mut first, mut last, mut status) = (0, data.len() - 1, "200 OK".to_string());
        if let Some((from, to)) = range.as_deref().and_then(|range| range.split_once('-')) {
            first = from.parse().ok()?;
            last = to.parse().unwrap_or(last);
            status = format!("206 Partial Content\r\nContent-Range: bytes {first}-{last}/{}", data.len());
        }
        starts.lock().unwrap().push(first);
        let length = last + 1 - first;
        let head =
            format!("HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nETag: \"one\"\r\nContent-Length: {length}\r\n\r\n");
        stream.write_all(head.as_bytes()).ok()?;
        for part in data[first..=last].chunks(16 * 1024) {
            stream.write_all(part).ok()?;
            sent.fetch_add(part.len(), Ordering::SeqCst);
        }
    }
}

fn bytes(len: usize) -> Vec<u8> {
    let mut state = len as u64 | 1;
    let next = || {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 56) as u8
    };
    std::iter::repeat_with(next).take(len).collect()
}

/// A torrent of `path` with one web seed.
fn torrent(path: &Path, web_seed: String) -> Vec<u8> {
    let options = librqbit::CreateTorrentOptions { piece_length: Some(PIECE as u32), ..Default::default() };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
        let mut made = librqbit::create_torrent(path, options, &spawner).await.unwrap();
        made.meta.url_list = vec![web_seed];
        made.as_bytes().unwrap().to_vec()
    })
}

/// A file to share, its server and its torrent, and folders to download to.
struct Setup {
    dir: TempDir,
    data: Vec<u8>,
    server: Server,
    torrent: Vec<u8>,
}

impl Setup {
    fn new(len: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = bytes(len);
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("Data.p4k"), &data).unwrap();
        let server = Server::start(&shared);
        let torrent = torrent(&shared.join("Data.p4k"), server.url("Data.p4k"));
        Self { dir, data, server, torrent }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn start(&self, limits: Limits) -> Downloader {
        self.start_held(limits, None)
    }

    fn start_held(&self, limits: Limits, hold: Option<fn(&str) -> bool>) -> Downloader {
        let options = Options {
            state: self.path("state"),
            folder: self.path("default"),
            limits,
            hold,
            user_agent: "test".into(),
            offline: true,
        };
        Downloader::start(options).unwrap()
    }

    /// Downloads some of the file, slowly, and returns its task.
    fn some(&self, downloader: &Downloader, id: u64) -> Task {
        wait(downloader, id, "some of it", |task| task.status == Status::Live && task.downloaded_bytes > 300_000)
    }
}

const SLOW: Limits = Limits { download: Some(512 * 1024), upload: None };
const FAST: Limits = Limits { download: None, upload: None };

fn task(downloader: &Downloader, id: u64) -> Task {
    downloader.tasks().into_iter().find(|task| task.id == id).unwrap()
}

fn wait(downloader: &Downloader, id: u64, what: &str, done: impl Fn(&Task) -> bool) -> Task {
    let started = Instant::now();
    loop {
        let task = task(downloader, id);
        if done(&task) {
            return task;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "no {what}: {task:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn finished(downloader: &Downloader, id: u64) -> Task {
    wait(downloader, id, "end", |task| task.status == Status::Finished)
}

#[test]
fn a_torrent_comes_from_its_web_seed() {
    let setup = Setup::new(3_000_000);
    let downloader = setup.start(FAST);
    let folder = setup.path("game/LIVE");
    let trackers = ["udp://tracker.example.org:1337/announce".to_string()];
    let id = downloader.add_torrent(&setup.torrent, Some(&folder), &trackers).unwrap();
    assert_eq!(downloader.add_torrent(&setup.torrent, None, &[]).unwrap(), id);

    let task = finished(&downloader, id);
    assert_eq!((task.name.as_str(), task.total_bytes), ("Data.p4k", 3_000_000));
    assert_eq!((task.downloaded_bytes, task.progress), (3_000_000, 1.0));
    assert_eq!(task.output_folder, folder);
    assert!(std::fs::read(folder.join("Data.p4k")).unwrap() == setup.data);

    // It leaves the session, is not saved for the next start, and its file
    // stays whatever is asked.
    let saved = setup.path("state/session/session.json");
    let started = Instant::now();
    while std::fs::read_to_string(&saved).unwrap().contains("Data.p4k")
        || std::fs::read_to_string(&saved).unwrap().contains("info_hash")
    {
        assert!(started.elapsed() < Duration::from_secs(10), "still in the session");
        std::thread::sleep(Duration::from_millis(50));
    }
    downloader.remove(id, true).unwrap();
    assert!(downloader.tasks().is_empty());
    assert!(folder.join("Data.p4k").exists());
    assert!(matches!(downloader.pause(id), Err(Error::NoTask)));
    assert!(matches!(downloader.add_torrent(b"no torrent", None, &[]), Err(Error::BadTorrent(_))));
}

#[test]
fn a_file_that_is_there_is_repaired() {
    for change in ["damaged", "shorter", "longer"] {
        let setup = Setup::new(40 * PIECE + 1000);
        let folder = setup.path("LIVE");
        std::fs::create_dir(&folder).unwrap();
        let mut old = setup.data.clone();
        match change {
            "damaged" => old[7 * PIECE + 5] ^= 1,
            "shorter" => old.truncate(38 * PIECE + 10),
            _ => old.extend(bytes(3 * PIECE)),
        }
        std::fs::write(folder.join("Data.p4k"), old).unwrap();
        let downloader = setup.start(FAST);
        let id = downloader.add_torrent(&setup.torrent, Some(&folder), &[]).unwrap();
        finished(&downloader, id);
        let new = std::fs::read(folder.join("Data.p4k")).unwrap();
        assert!(new == setup.data, "{change}: {} bytes of {}", new.len(), setup.data.len());
        // Only what was wrong came over the net.
        assert!(setup.server.sent() <= 4 * PIECE, "{change}: {} bytes", setup.server.sent());
    }
}

#[test]
fn several_files_get_a_folder_in_the_default_one() {
    let setup = Setup::new(10);
    let pack = setup.path("shared/pack");
    std::fs::create_dir_all(pack.join("sub")).unwrap();
    let (a, b) = (bytes(100_000), bytes(150_001));
    std::fs::write(pack.join("a.bin"), &a).unwrap();
    std::fs::write(pack.join("sub/b.bin"), &b).unwrap();
    let torrent = torrent(&pack, setup.server.url(""));
    let downloader = setup.start(FAST);
    let id = downloader.add_torrent(&torrent, None, &[]).unwrap();
    finished(&downloader, id);
    assert!(std::fs::read(setup.path("default/pack/a.bin")).unwrap() == a);
    assert!(std::fs::read(setup.path("default/pack/sub/b.bin")).unwrap() == b);
}

#[test]
fn pausing_stops_it_and_limits_change_while_it_runs() {
    let setup = Setup::new(6_000_000);
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    // The first second's worth comes at once; after that the limit holds.
    std::thread::sleep(Duration::from_millis(500));
    let before = task(&downloader, id).downloaded_bytes;
    std::thread::sleep(Duration::from_millis(1500));
    let came = task(&downloader, id).downloaded_bytes - before;
    assert!((500_000..1_200_000).contains(&came), "{came}");
    assert_eq!(Stats::of(&downloader.tasks()).num_active, 1);

    downloader.pause_all().unwrap();
    let paused = wait(&downloader, id, "pause", |task| task.status == Status::Paused);
    let sent = setup.server.sent();
    std::thread::sleep(Duration::from_millis(700));
    let later = task(&downloader, id);
    assert_eq!((later.status, later.downloaded_bytes), (Status::Paused, paused.downloaded_bytes));
    assert_eq!((later.download_speed, setup.server.sent()), (0, sent));
    assert_eq!(Stats::of(&downloader.tasks()).num_waiting, 1);

    downloader.resume_all().unwrap();
    downloader.set_limits(FAST);
    let started = Instant::now();
    finished(&downloader, id);
    // At the old limit the rest would take about ten seconds.
    assert!(started.elapsed() < Duration::from_secs(6), "{:?}", started.elapsed());
    assert!(std::fs::read(setup.path("default/Data.p4k")).unwrap() == setup.data);
}

#[test]
fn a_restart_goes_on_where_it_was() {
    let setup = Setup::new(6_000_000);
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    let before = setup.some(&downloader, id).downloaded_bytes;
    drop(downloader);

    // Running before: running again, and nothing that was there comes twice.
    let sent = setup.server.sent();
    let downloader = setup.start(SLOW);
    let there = wait(&downloader, id, "check", |task| task.status == Status::Live).downloaded_bytes;
    // A piece whose check the stop cut short is fetched again.
    assert!(there + 2 * PIECE as u64 >= before, "{there} of {before}");
    downloader.pause(id).unwrap();
    wait(&downloader, id, "pause", |task| task.status == Status::Paused);
    drop(downloader);

    // Paused before: still paused.
    let downloader = setup.start(FAST);
    wait(&downloader, id, "pause", |task| task.status == Status::Paused);
    downloader.resume(id).unwrap();
    finished(&downloader, id);
    assert!(std::fs::read(setup.path("default/Data.p4k")).unwrap() == setup.data);
    let again = setup.server.sent() - sent;
    // What was under way at each of the two stops may be fetched again: 8 pieces.
    assert!(again < setup.data.len() - there as usize + 2 * 9 * PIECE, "{again} of {there}");
    drop(downloader);

    // Finished ones are shown until the program closes.
    assert!(setup.start(FAST).tasks().is_empty());
}

/// As the RSI Launcher does with the game's archive.
#[test]
fn what_another_program_wrote_meanwhile_stays_until_the_user_wants_it_replaced() {
    for (restarts, longer) in [(false, false), (true, false), (true, true)] {
        let setup = Setup::new(6_000_000);
        let path = setup.path("default/Data.p4k");
        // The pieces that were there are wrong then, and the session doesn't know.
        let damage = || {
            let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.write_all(&[7; 250_000]).unwrap();
            if longer {
                file.set_len(7_000_000).unwrap();
            }
            file.set_modified(std::time::SystemTime::now() + Duration::from_secs(60)).unwrap();
        };
        let downloader = setup.start(SLOW);
        let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
        setup.some(&downloader, id);
        let downloader = if restarts {
            drop(downloader);
            damage();
            let downloader = setup.start(FAST);
            assert!(downloader.changed());
            downloader
        } else {
            downloader.pause(id).unwrap();
            damage();
            downloader.set_limits(FAST);
            downloader
        };
        let theirs = std::fs::read(&path).unwrap();
        std::thread::sleep(Duration::from_millis(600));
        assert!(matches!(downloader.resume(id), Err(Error::Changed(changed)) if changed == id));
        let paused = task(&downloader, id);
        assert!(paused.status == Status::Paused && paused.downloaded_bytes > 300_000, "{paused:?}");
        assert!(std::fs::read(&path).unwrap() == theirs, "{restarts} {longer}");
        // Also after another start, which has nothing new to say.
        let downloader = if longer {
            drop(downloader);
            // Nor if the list is lost.
            std::fs::remove_file(setup.path("state/tasks.json")).unwrap();
            let downloader = setup.start(FAST);
            assert!(!downloader.changed());
            assert!(matches!(downloader.resume(id), Err(Error::Changed(_))));
            downloader
        } else {
            downloader
        };
        assert!(std::fs::read(&path).unwrap() == theirs);
        downloader.overwrite(id).unwrap();
        finished(&downloader, id);
        assert!(std::fs::read(&path).unwrap() == setup.data, "{restarts} {longer}");
        drop(downloader);
        assert!(std::fs::read_dir(setup.path("state/aside")).map_or(0, Iterator::count) == 0);
    }
}

/// The program was killed, so it couldn't note how the files were at the end.
#[test]
fn a_crash_is_not_taken_for_another_program() {
    for gone in [false, true] {
        let setup = Setup::new(6_000_000);
        let (state, path) = (setup.path("state"), setup.path("default/Data.p4k"));
        let downloader = setup.start(SLOW);
        let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
        setup.some(&downloader, id);
        std::thread::sleep(Duration::from_millis(600));
        let noted = std::fs::read(state.join("tasks.json")).unwrap();
        assert!(String::from_utf8_lossy(&noted).contains("\"during\": \"Download\""));
        drop(downloader);
        std::fs::write(state.join("tasks.json"), &noted).unwrap();
        if gone {
            std::fs::remove_file(&path).unwrap();
        }
        let downloader = setup.start(FAST);
        assert!(!downloader.changed());
        finished(&downloader, id);
        assert!(std::fs::read(&path).unwrap() == setup.data, "{gone}");
    }
}

/// Checking an older archive of the game takes minutes, and only then does it
/// get its new length.
#[test]
fn a_check_that_was_cut_short_goes_on_without_a_question() {
    for held in [false, true] {
        let setup = Setup::new(6_000_000);
        let (list, path) = (setup.path("state/tasks.json"), setup.path("default/Data.p4k"));
        let older = bytes(5_000_000);
        std::fs::create_dir(setup.path("default")).unwrap();
        std::fs::write(&path, &older).unwrap();
        let downloader = setup.start(SLOW);
        let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
        downloader.pause(id).unwrap();
        wait(&downloader, id, "pause", |task| task.status == Status::Paused);
        // The check is through or was stopped. Neither is news.
        std::thread::sleep(Duration::from_millis(700));
        downloader.resume(id).unwrap();
        drop(downloader);
        // As it was when the check began.
        std::fs::write(&path, &older).unwrap();
        let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
        let left = &mut json["tasks"][0]["left"];
        left["during"] = "Check".into();
        left["files"][0]["bytes"] = older.len().into();
        std::fs::write(&list, json.to_string()).unwrap();
        let downloader = setup.start_held(FAST, Some(if held { |_| true } else { |_| false }));
        assert!(!downloader.changed() && downloader.held() == held);
        if held {
            // The launcher is at work on it.
            std::thread::sleep(Duration::from_millis(600));
            assert!(std::fs::read(&path).unwrap() == older);
            assert_eq!(task(&downloader, id).status, Status::Paused);
            downloader.resume(id).unwrap();
        }
        finished(&downloader, id);
        assert!(std::fs::read(&path).unwrap() == setup.data, "{held}");
    }
}

/// After a power failure: the pieces were noted, but never reached the disk.
#[test]
fn what_a_crash_lost_is_downloaded_again() {
    let setup = Setup::new(6_000_000);
    let (list, path) = (setup.path("state/tasks.json"), setup.path("default/Data.p4k"));
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    drop(downloader);
    let written = std::fs::metadata(&path).unwrap().modified().unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    (&file).write_all(&[0; 3 * PIECE]).unwrap();
    file.set_modified(written).unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
    json["tasks"][0]["left"]["during"] = "Download".into();
    std::fs::write(&list, json.to_string()).unwrap();
    let downloader = setup.start(FAST);
    assert!(!downloader.changed());
    finished(&downloader, id);
    assert!(std::fs::read(&path).unwrap() == setup.data);
}

/// Killed before it was noted that there is a file.
#[test]
fn a_crash_right_after_the_start_is_its_own() {
    let setup = Setup::new(6_000_000);
    let list = setup.path("state/tasks.json");
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    drop(downloader);
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
    let left = &mut json["tasks"][0]["left"];
    (left["during"], left["files"][0]) = ("Download".into(), serde_json::Value::Null);
    std::fs::write(&list, json.to_string()).unwrap();
    let downloader = setup.start(FAST);
    assert!(!downloader.changed());
    finished(&downloader, id);
}

/// The user resumed it, and closed the program before its check was through.
#[test]
fn one_that_was_to_go_on_does_after_a_restart() {
    let setup = Setup::new(6_000_000);
    let (list, session) = (setup.path("state/tasks.json"), setup.path("state/session/session.json"));
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    downloader.pause(id).unwrap();
    drop(downloader);
    assert!(std::fs::read_to_string(&session).unwrap().contains("\"is_paused\":true"));
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
    assert_eq!(json["tasks"][0]["paused"], true);
    json["tasks"][0]["paused"] = false.into();
    std::fs::write(&list, json.to_string()).unwrap();
    finished(&setup.start(FAST), id);
}

/// "Pause all" during a check: the session doesn't know of it yet.
#[test]
fn one_that_was_to_pause_does_after_a_restart() {
    let setup = Setup::new(6_000_000);
    let list = setup.path("state/tasks.json");
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    drop(downloader);
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
    json["tasks"][0]["paused"] = true.into();
    std::fs::write(&list, json.to_string()).unwrap();
    let downloader = setup.start(FAST);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(task(&downloader, id).status, Status::Paused);
    downloader.resume(id).unwrap();
    finished(&downloader, id);
}

/// The game is on a disk that wasn't there at one start.
#[test]
fn files_that_were_away_for_a_while_are_not_downloaded_again() {
    // Paused by the user, held for the launcher, or noticed while it was open.
    for how in ["paused", "held", "open"] {
        let setup = Setup::new(6_000_000);
        let (path, away) = (setup.path("default/Data.p4k"), setup.path("away"));
        let downloader = setup.start(SLOW);
        let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
        wait(&downloader, id, "half of it", |task| task.status == Status::Live && task.downloaded_bytes > 2_000_000);
        if how == "paused" {
            downloader.pause(id).unwrap();
        }
        let downloader = if how == "open" {
            // Not noted as it is right now, but as it was some time before.
            let noted = || {
                let json = std::fs::read(setup.path("state/tasks.json")).unwrap();
                serde_json::from_slice::<serde_json::Value>(&json).unwrap()["tasks"][0]["left"]["files"][0].is_object()
            };
            wait(&downloader, id, "note", |_| noted());
            std::fs::rename(&path, &away).unwrap();
            downloader.pause(id).unwrap();
            std::thread::sleep(Duration::from_millis(600));
            downloader.set_limits(FAST);
            downloader
        } else {
            drop(downloader);
            std::fs::rename(&path, &away).unwrap();
            let downloader = setup.start_held(FAST, Some(if how == "held" { |_| true } else { |_| false }));
            std::thread::sleep(Duration::from_millis(600));
            downloader
        };
        assert!(!downloader.changed() && task(&downloader, id).status == Status::Paused);
        std::fs::rename(&away, &path).unwrap();
        let sent = setup.server.sent();
        downloader.resume(id).unwrap();
        finished(&downloader, id);
        assert!(std::fs::read(&path).unwrap() == setup.data, "{how}");
        assert!(setup.server.sent() - sent < 4_800_000, "{how} {}", setup.server.sent() - sent);
    }
}

/// What a check does at its end may hit a file that the launcher changes.
#[test]
fn pausing_stops_a_check_at_once() {
    let setup = Setup::new(1);
    let path = setup.path("default/Data.p4k");
    std::fs::create_dir(setup.path("default")).unwrap();
    let older = std::fs::File::create(&path).unwrap();
    // Holes, which take no room.
    older.set_len(1_000_000_000).unwrap();
    let (size, piece) = (1_200_000_000_usize, 4 << 20);
    let info = format!("d6:lengthi{size}e4:name8:Data.p4k12:piece lengthi{piece}e6:pieces");
    let count = size.div_ceil(piece) * 20;
    let torrent = [format!("d4:info{info}{count}:").into_bytes(), vec![1; count], b"ee".to_vec()].concat();
    let downloader = setup.start(FAST);
    let id = downloader.add_torrent(&torrent, None, &[]).unwrap();
    wait(&downloader, id, "check", |task| task.status == Status::Checking);
    downloader.pause(id).unwrap();
    assert_eq!(task(&downloader, id).status, Status::Paused);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(older.metadata().unwrap().len(), 1_000_000_000);
    // From the start then, and no question about it.
    downloader.resume(id).unwrap();
    assert_eq!(wait(&downloader, id, "check", |task| task.status == Status::Checking).total_bytes, size as u64);
}

/// Paused before its first check was through, and the launcher may come.
#[test]
fn a_paused_one_is_not_read_at_the_next_start() {
    let setup = Setup::new(6_000_000);
    let (path, session) = (setup.path("default/Data.p4k"), setup.path("state/session"));
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    downloader.pause(id).unwrap();
    drop(downloader);
    let hash = mdm_torrent::info_hash_of(&setup.torrent).unwrap();
    std::fs::remove_file(session.join(format!("{hash}.bitv"))).unwrap();
    let downloader = setup.start(FAST);
    assert!(!session.join(format!("{hash}.torrent")).exists());
    assert_eq!(task(&downloader, id).status, Status::Paused);
    downloader.resume(id).unwrap();
    finished(&downloader, id);
    assert!(std::fs::read(&path).unwrap() == setup.data);
}

/// Without a note of its pieces all of it would be read, and then get a length
/// under the launcher's hands.
#[test]
fn one_that_is_held_is_not_even_checked() {
    let setup = Setup::new(6_000_000);
    let (path, session) = (setup.path("default/Data.p4k"), setup.path("state/session"));
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    drop(downloader);
    let hash = mdm_torrent::info_hash_of(&setup.torrent).unwrap();
    std::fs::remove_file(session.join(format!("{hash}.bitv"))).unwrap();
    let downloader = setup.start_held(FAST, Some(|_| true));
    assert!(downloader.held() && !downloader.changed());
    assert!(!session.join(format!("{hash}.torrent")).exists() && path.exists());
    assert_eq!(task(&downloader, id).status, Status::Paused);
    downloader.remove(id, true).unwrap();
    assert!(!path.exists() && downloader.tasks().is_empty());
}

#[test]
fn one_that_is_held_waits_for_the_user() {
    let setup = Setup::new(6_000_000);
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    drop(downloader);
    let downloader = setup.start_held(FAST, Some(|name| name == "Data.p4k"));
    assert!(downloader.held());
    wait(&downloader, id, "pause", |task| task.status == Status::Paused);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(task(&downloader, id).status, Status::Paused);
    downloader.resume(id).unwrap();
    finished(&downloader, id);
    drop(downloader);
    assert!(!setup.start_held(FAST, Some(|_| false)).held());
}

#[test]
fn a_removed_download_takes_its_files_along_when_asked() {
    let setup = Setup::new(6_000_000);
    let downloader = setup.start(SLOW);
    for (delete, left) in [(false, true), (true, false)] {
        let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
        setup.some(&downloader, id);
        downloader.remove(id, delete).unwrap();
        assert!(downloader.tasks().is_empty());
        assert_eq!(setup.path("default/Data.p4k").exists(), left);
    }
}

#[test]
fn a_damaged_list_is_made_again_from_the_session() {
    let setup = Setup::new(6_000_000);
    let downloader = setup.start(SLOW);
    let id = downloader.add_torrent(&setup.torrent, None, &[]).unwrap();
    setup.some(&downloader, id);
    drop(downloader);
    std::fs::write(setup.path("state/tasks.json"), "{\"tasks\": [").unwrap();

    let downloader = setup.start(FAST);
    let tasks = downloader.tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!((tasks[0].name.as_str(), &tasks[0].output_folder), ("Data.p4k", &setup.path("default")));
    finished(&downloader, tasks[0].id);
    assert!(setup.path("state/tasks.json.broken").exists());
}

#[cfg(unix)]
#[test]
fn access_denied_is_told_apart_and_can_be_tried_again() {
    use std::os::unix::fs::PermissionsExt;
    let setup = Setup::new(2_000_000);
    let folder = setup.path("program-files");
    std::fs::create_dir(&folder).unwrap();
    let set = |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    set(0o500);
    let downloader = setup.start(SLOW);
    let denied = |error: Error| matches!(error, Error::AccessDenied(path) if path == folder);
    let url = setup.server.url("Data.p4k");
    let torrent = downloader.add_torrent(&setup.torrent, Some(&folder), &[]);
    let file = downloader.add_file(&url, Some(&folder), "copy.bin");
    assert!(denied(torrent.unwrap_err()) && denied(file.unwrap_err()));
    assert!(downloader.tasks().is_empty());
    assert_eq!(setup.server.sent(), 0);

    // Lost while it was paused.
    set(0o700);
    let id = downloader.add_torrent(&setup.torrent, Some(&folder), &[]).unwrap();
    setup.some(&downloader, id);
    downloader.pause(id).unwrap();
    set(0o500);
    assert!(denied(downloader.resume(id).unwrap_err()));
    set(0o700);
    downloader.resume(id).unwrap();
    downloader.set_limits(FAST);
    finished(&downloader, id);
}

#[test]
fn a_web_file_is_paused_kept_over_a_restart_and_finished() {
    let setup = Setup::new(6_000_000);
    let downloader = setup.start(SLOW);
    let url = setup.server.url("Data.p4k");
    let id = downloader.add_file(&url, None, "copy.bin").unwrap();
    assert_eq!(downloader.add_file(&url, None, "copy.bin").unwrap(), id);
    setup.some(&downloader, id);
    downloader.pause(id).unwrap();
    let paused = task(&downloader, id);
    assert_eq!((paused.status, paused.total_bytes), (Status::Paused, 6_000_000));
    assert!(paused.downloaded_bytes > 300_000);
    drop(downloader);

    setup.server.starts.lock().unwrap().clear();
    let downloader = setup.start(FAST);
    assert_eq!(task(&downloader, id), paused);
    downloader.resume(id).unwrap();
    finished(&downloader, id);
    assert!(std::fs::read(setup.path("default/copy.bin")).unwrap() == setup.data);
    // No part from its beginning.
    let starts = setup.server.starts.lock().unwrap().clone();
    assert!(!starts.is_empty() && !starts.contains(&0), "{starts:?}");

    let missing = downloader.add_file(&setup.server.url("none"), None, "none.bin").unwrap();
    let failed = wait(&downloader, missing, "error", |task| task.status == Status::Error);
    assert!(failed.error.unwrap().contains("404"));
    downloader.remove(missing, true).unwrap();
    assert_eq!(std::fs::read_dir(setup.path("default")).unwrap().count(), 1);

    assert!(matches!(downloader.add_file("ftp://127.0.0.1/a", None, "a"), Err(Error::NotAnAddress)));
    assert!(downloader.add_file(&url, None, "../a").is_err());
}

/// The launcher installed the game where v3 had only begun to.
#[test]
fn a_file_that_came_after_the_old_apps_download_was_taken_over_is_asked_about() {
    let setup = Setup::new(2_000_000);
    let (old, folder) = (setup.path("rqbit-session"), setup.path("LIVE"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir(&folder).unwrap();
    let hash = mdm_torrent::info_hash_of(&setup.torrent).unwrap();
    let session = serde_json::json!({ "torrents": { "0": { "info_hash": hash, "output_folder": folder } } });
    std::fs::write(old.join("session.json"), session.to_string()).unwrap();
    std::fs::write(old.join(format!("{hash}.torrent")), &setup.torrent).unwrap();
    let downloader = setup.start(FAST);
    assert_eq!(downloader.import_v3(&setup.path("")).unwrap(), 1);
    let id = downloader.tasks()[0].id;
    wait(&downloader, id, "pause", |task| task.status == Status::Paused);
    std::thread::sleep(Duration::from_millis(700));
    let theirs = vec![7; 2_000_000];
    std::fs::write(folder.join("Data.p4k"), &theirs).unwrap();
    assert!(matches!(downloader.resume(id), Err(Error::Changed(_))));
    assert!(std::fs::read(folder.join("Data.p4k")).unwrap() == theirs);
    downloader.overwrite(id).unwrap();
    finished(&downloader, id);
    assert!(std::fs::read(folder.join("Data.p4k")).unwrap() == setup.data);
}

/// The game was updated since v3 began to download it.
#[test]
fn a_newer_file_survives_taking_over_the_old_apps_download() {
    let setup = Setup::new(2_000_000);
    let (old, folder) = (setup.path("rqbit-session"), setup.path("LIVE"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir(&folder).unwrap();
    let newer = bytes(2_500_000);
    std::fs::write(folder.join("Data.p4k"), &newer).unwrap();
    let hash = mdm_torrent::info_hash_of(&setup.torrent).unwrap();
    let session = serde_json::json!({ "torrents": { "0": { "info_hash": hash, "output_folder": folder } } });
    std::fs::write(old.join("session.json"), session.to_string()).unwrap();
    std::fs::write(old.join(format!("{hash}.torrent")), &setup.torrent).unwrap();
    let downloader = setup.start(FAST);
    assert_eq!(downloader.import_v3(&setup.path("")).unwrap(), 1);
    let id = downloader.tasks()[0].id;
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(task(&downloader, id).status, Status::Paused);
    assert!(std::fs::read(folder.join("Data.p4k")).unwrap() == newer);
    downloader.remove(id, true).unwrap();
    assert!(downloader.tasks().is_empty() && folder.join("Data.p4k").exists());
}

#[test]
fn the_old_apps_downloads_are_taken_over_once_and_only_read() {
    let setup = Setup::new(2_000_000);
    // As v3 leaves them: the file with some of its pieces, and its session.
    let (old, folder) = (setup.path("downloader"), setup.path("LIVE"));
    std::fs::create_dir_all(old.join("rqbit-session")).unwrap();
    std::fs::create_dir(&folder).unwrap();
    let mut partial = setup.data.clone();
    partial[1_000_000..].fill(0);
    std::fs::write(folder.join("Data.p4k"), &partial).unwrap();
    let hash = mdm_torrent::info_hash_of(&setup.torrent).unwrap();
    let session = serde_json::json!({ "torrents": { "0": {
        "trackers": ["udp://tracker.example.org:1337/announce"],
        "info_hash": hash,
        "only_files": null,
        "is_paused": false,
        "output_folder": folder,
    }, "1": { "info_hash": "../../etc", "output_folder": "/" } } });
    std::fs::write(old.join("rqbit-session/session.json"), session.to_string()).unwrap();
    std::fs::write(old.join(format!("rqbit-session/{hash}.torrent")), &setup.torrent).unwrap();
    // Which pieces it had: half of them.
    std::fs::write(old.join(format!("rqbit-session/{hash}.bitv")), [0xF0; 2]).unwrap();
    let listing = || {
        let files = std::fs::read_dir(old.join("rqbit-session")).unwrap().map(|file| file.unwrap());
        let mut files: Vec<_> = files.map(|file| (file.path(), file.metadata().unwrap().modified().unwrap())).collect();
        files.sort();
        files
    };
    let before = listing();

    let state = setup.path("state");
    assert!(!is_waiting(&state, None) && is_waiting(&state, Some(&old)));
    let downloader = setup.start(FAST);
    assert_eq!(downloader.import_v3(&old).unwrap(), 1);
    assert!(is_waiting(&state, None));
    let id = downloader.tasks()[0].id;
    // Nothing touches the file before the user says so.
    std::thread::sleep(Duration::from_millis(600));
    let taken = task(&downloader, id);
    assert!(taken.status == Status::Paused && taken.downloaded_bytes == 1_000_000, "{taken:?}");
    assert!(std::fs::read(folder.join("Data.p4k")).unwrap() == partial);
    assert_eq!(setup.server.sent(), 0);
    downloader.resume(id).unwrap();
    finished(&downloader, id);
    assert!(std::fs::read(folder.join("Data.p4k")).unwrap() == setup.data);
    assert!(setup.server.sent() < 1_100_000);
    drop(downloader);

    assert!(!is_waiting(&state, Some(&old)));
    let downloader = setup.start(FAST);
    assert_eq!(downloader.import_v3(&old).unwrap(), 0);
    assert!(downloader.tasks().is_empty());
    assert_eq!(listing(), before);
}

/// The shape the page's demo content has.
#[test]
fn tasks_read_the_demo_file() {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Demo {
        global_stat: Stats,
        tasks: Vec<Task>,
    }
    let demo: Demo = serde_json::from_str(include_str!("../../../demo/downloads.json")).unwrap();
    assert_eq!((Stats::of(&demo.tasks).num_active, demo.global_stat.num_active), (2, 2));
    assert_eq!(Stats::of(&demo.tasks).num_waiting, demo.global_stat.num_waiting);
}
