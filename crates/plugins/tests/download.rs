//! Packages on the way from the net: connections that break, servers that do as
//! they like, and a user who changes their mind.

#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::catalogue::{FetchError, index_path};
use sctoolbox_plugins::download::Progress;
use sctoolbox_plugins::native::{Http, Opened, Request, Response};
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::signing::Subject;
use sctoolbox_plugins::store::{Config, InstallError, Offer};
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, TestKey, archive, test_keys};
use sctoolbox_plugins::{Channel, HostError, Plugins};
use serde_json::json;
use sha2::{Digest, Sha512};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const BASE: &str = "https://plugins.example.org/download";

/// How the server treats one connection.
#[derive(Clone, Copy, Debug)]
enum Way {
    Whole,
    /// So many bytes, then the connection breaks.
    Breaks(usize),
    /// It ends early without saying so.
    Short(usize),
    /// From the start, whatever was asked for.
    Anew,
    /// More than there is.
    Long,
    Status(u16),
    /// So many bytes, then nothing for a long time.
    Stands(usize),
}

#[derive(Default)]
struct Server {
    index: FakeWeb,
    file: Mutex<Vec<u8>>,
    /// For each connection, the last one for all that follow.
    ways: Mutex<Vec<Way>>,
    /// What was asked for: from which byte on.
    asked: Mutex<Vec<u64>>,
    sent: Arc<AtomicU64>,
}

struct Body {
    bytes: std::io::Cursor<Vec<u8>>,
    end: Way,
    sent: Arc<AtomicU64>,
}

impl Read for Body {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let read = self.bytes.read(into)?;
        self.sent.fetch_add(read as u64, Ordering::Relaxed);
        match self.end {
            Way::Breaks(_) if read == 0 => Err(std::io::ErrorKind::ConnectionReset.into()),
            Way::Stands(_) if read == 0 => {
                std::thread::sleep(Duration::from_secs(5));
                Ok(0)
            }
            _ => Ok(read),
        }
    }
}

impl Http for Server {
    fn send(&self, request: &Request) -> Result<Response, HostError> {
        self.index.send(request)
    }

    fn open(&self, request: &Request) -> Result<Opened, HostError> {
        let file = self.file.lock().unwrap().clone();
        let range = request.headers.iter().find(|(name, _)| name == "range").map(|(_, range)| range.clone());
        let from = range.map_or(0, |range| range["bytes=".len()..range.len() - 1].parse::<usize>().unwrap());
        self.asked.lock().unwrap().push(from as u64);
        let mut ways = self.ways.lock().unwrap();
        let way = if ways.len() > 1 { ways.remove(0) } else { ways[0] };
        let (status, at, end) = match way {
            Way::Status(status) => (status, 0, 0),
            Way::Anew | Way::Long => (200, 0, file.len()),
            Way::Breaks(bytes) | Way::Short(bytes) | Way::Stands(bytes) => (206, from, (from + bytes).min(file.len())),
            Way::Whole => (206, from, file.len()),
        };
        let mut bytes = file[at..end].to_vec();
        if matches!(way, Way::Long) {
            bytes.extend([0; 1000]);
        }
        let status = if status == 206 && from == 0 { 200 } else { status };
        let headers = vec![("Content-Range".into(), format!("bytes {at}-{}/{}", file.len() - 1, file.len()))];
        let body = Body { bytes: std::io::Cursor::new(bytes), end: way, sent: self.sent.clone() };
        Ok(Opened { status, headers, body: Box::new(body) })
    }
}

struct Bench {
    folder: tempfile::TempDir,
    server: Arc<Server>,
    plugins: Plugins,
    size: u64,
}

static KEY: LazyLock<TestKey> = LazyLock::new(|| TestKey::new(1));
/// A signed plugin of two megabytes, and the index with it. Signing takes a
/// moment.
static SIGNED: LazyLock<(Vec<u8>, Vec<u8>)> = LazyLock::new(signed);

fn signed() -> (Vec<u8>, Vec<u8>) {
    let text = json!({ "en": "Test" });
    let manifest = json!({ "id": "test", "name": text, "description": text, "version": "1.0.0", "api": "1.0",
        "icon": "puzzle", "author": "test", "main": "main.js", "channel": "stable" });
    let mut noise = vec![0; 2 << 20];
    noise.iter_mut().fold(1_u32, |state, byte| {
        *byte = (state >> 24) as u8;
        state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223)
    });
    let content = archive(&[
        ("manifest.json", manifest.to_string().as_bytes()),
        ("main.js", b"var __plugin = {}"),
        ("assets/a.bin", &noise),
    ]);
    let subject = Subject::Plugin { id: "test".into(), version: "1.0.0".parse().unwrap(), channel: Channel::Stable };
    let file = KEY.sign(subject, &content);
    let hash: String = Sha512::digest(&file).iter().map(|byte| format!("{byte:02x}")).collect();
    let picture = json!({ "file": "test-1.0.0/icon.svg", "sha512": "0".repeat(128) });
    let index = json!({ "plugins": [{ "id": "test", "version": "1.0.0", "name": text, "description": text,
        "author": "test", "file": "test-1.0.0/test.sctplug", "sha512": hash, "size": file.len(), "api": "1.0",
        "icon": "puzzle", "source": "open", "iconFile": picture, "screenshot": picture }] });
    let subject = Subject::Index { channel: Channel::Stable, serial: 1, expires: u64::MAX };
    let index = KEY.sign(subject, index.to_string().as_bytes());
    (file, index)
}

fn bench(ways: &[Way]) -> Bench {
    let (file, index) = SIGNED.clone();
    let server = Arc::new(Server { ways: Mutex::new(ways.to_vec()), ..Server::default() });
    server.index.put(&format!("{BASE}/{}", index_path(Channel::Stable)), index);
    let size = file.len() as u64;
    *server.file.lock().unwrap() = file;
    let folder = tempfile::tempdir().unwrap();
    let plugins = open(&folder, &server);
    Bench { folder, server, plugins, size }
}

fn open(folder: &tempfile::TempDir, server: &Arc<Server>) -> Plugins {
    Plugins::open(Config {
        folder: folder.path().into(),
        bundled: None,
        app: Arc::new(FakeApp::default()),
        http: server.clone(),
        elevate: Arc::new(NoElevation),
        keys: test_keys(&KEY, &TestKey::new(2)),
        base: BASE.into(),
        only: None,
        extend: Box::new(|modules| modules),
        changed: Arc::new(|| {}),
    })
}

impl Bench {
    fn offer(&self, progress: &Progress) -> Result<Offer, InstallError> {
        self.plugins.offer("test", Channel::Stable, progress)
    }

    /// What is in the folder of the packages.
    fn files(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.folder.path().join("packages")).into_iter().flatten();
        entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
    }

    fn asked(&self) -> Vec<u64> {
        self.server.asked.lock().unwrap().clone()
    }
}

#[test]
fn a_download_that_breaks_off_goes_on_where_it_was() {
    const PART: usize = 700_000;
    let bench = bench(&[Way::Breaks(PART), Way::Short(PART), Way::Whole]);
    let progress = Progress::default();
    let offer = bench.offer(&progress).unwrap();
    assert_eq!(bench.asked(), [0, PART as u64, 2 * PART as u64]);
    assert_eq!(progress.bytes(), (bench.size, bench.size));
    // Nothing came twice.
    assert_eq!(bench.server.sent.load(Ordering::Relaxed), bench.size);
    assert!(bench.files()[0].ends_with(".part"));
    bench.plugins.install(offer, false).unwrap();
    assert_eq!(bench.files(), ["test.sctplug"]);
    let item = bench.plugins.list().pop().unwrap();
    assert!(item.problem.is_none() && item.package.unwrap().asset("a.bin").unwrap().len() == 2 << 20);
}

#[test]
fn a_server_without_ranges_sends_it_all_again() {
    let bench = bench(&[Way::Breaks(500_000), Way::Anew]);
    drop(bench.offer(&Progress::default()).unwrap());
    assert_eq!(bench.asked(), [0, 500_000]);
    // An offer nobody took leaves nothing.
    assert!(bench.files().is_empty());
}

#[test]
fn what_can_not_be_had_is_given_up() {
    // Not there: asked for once.
    let gone = bench(&[Way::Status(404)]);
    let error = gone.offer(&Progress::default()).err().unwrap();
    assert!(matches!(&error, InstallError::Fetch(FetchError::Offline(why)) if why.contains("404")), "{error}");
    assert_eq!(gone.asked().len(), 1);
    // Larger than the index says.
    let long = bench(&[Way::Long]);
    let error = long.offer(&Progress::default()).err().unwrap();
    assert!(matches!(error, InstallError::Fetch(FetchError::Refused(_))), "{error}");
    // Another file than the index names.
    let other = bench(&[Way::Whole]);
    other.server.file.lock().unwrap()[100_000] ^= 1;
    let error = other.offer(&Progress::default()).err().unwrap();
    assert!(matches!(error, InstallError::Fetch(FetchError::Refused(_))), "{error}");
    assert!([gone, long, other].iter().all(|bench| bench.files().is_empty()));
}

#[test]
fn the_user_ends_a_download_at_any_time() {
    for way in [Way::Stands(300_000), Way::Breaks(1), Way::Status(503)] {
        let bench = bench(&[way]);
        let progress = Progress::default();
        std::thread::scope(|scope| {
            let offer = scope.spawn(|| bench.offer(&progress).err().unwrap());
            std::thread::sleep(Duration::from_millis(600));
            let cancelled = Instant::now();
            progress.cancel();
            let error = offer.join().unwrap();
            assert!(matches!(error, InstallError::Fetch(FetchError::Cancelled)), "{way:?}: {error}");
            assert!(cancelled.elapsed() < Duration::from_secs(1), "{way:?}: {:?}", cancelled.elapsed());
        });
        assert!(bench.files().is_empty(), "{way:?}");
    }
}

#[test]
fn what_was_left_half_done_is_gone_at_the_next_start() {
    let bench = bench(&[Way::Whole]);
    bench.plugins.install(bench.offer(&Progress::default()).unwrap(), false).unwrap();
    std::fs::write(bench.folder.path().join("packages/test-7.part"), "half").unwrap();
    let again = open(&bench.folder, &bench.server);
    assert_eq!((bench.files(), again.list().len()), (vec!["test.sctplug".to_string()], 1));
}
