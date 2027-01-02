//! A large file from the net, straight to disk: it can be watched and ended,
//! has no time limit as long as something arrives, and goes on where it was
//! when the connection breaks.

use crate::catalogue::FetchError;
use crate::native::{Http, Request};
use sha2::{Digest, Sha512};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};
use url::Url;

/// How far a download is, for whoever shows it, and the way to end it.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicU64,
    /// 0 until it is known.
    total: AtomicU64,
    cancelled: AtomicBool,
}

impl Progress {
    /// From 0 to 1; `None` before it has begun.
    pub fn share(&self) -> Option<f32> {
        let (done, total) = self.bytes();
        (total > 0).then_some((done as f64 / total as f64) as f32)
    }

    /// What is here, and the whole.
    pub fn bytes(&self) -> (u64, u64) {
        (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed))
    }

    /// It ends within a moment.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// For pictures of it, and tests.
    pub fn set(&self, done: u64, total: u64) {
        self.done.store(done, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
}

/// Without a byte for so long the connection counts as broken.
const STANDSTILL: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(30) };
/// Before each further try. They begin anew once one brought [`ENOUGH`].
const PAUSES: [Duration; 4] =
    [Duration::from_millis(250), Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)];
const ENOUGH: u64 = 256 << 10;
/// How often it is looked whether the user has ended it.
const LOOK: Duration = Duration::from_millis(100);

/// A file that is gone with this, unless it was moved elsewhere.
#[derive(Debug)]
pub(crate) struct Part(pub PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What the connection's thread has to say.
enum News {
    /// The bytes from here on: 0 when the server knows nothing of ranges.
    From(u64),
    Bytes(Vec<u8>),
    End,
}

enum Broken {
    /// Another try may help.
    For(String),
    Good(FetchError),
}

/// Writes the file to `into`, which is made anew. `size` and `sha512` are those
/// of the index.
pub(crate) fn download(
    http: &Arc<dyn Http>,
    url: &Url,
    into: &Path,
    (size, sha512): (u64, &str),
    progress: &Progress,
) -> Result<Part, FetchError> {
    let disk = |error: std::io::Error| FetchError::Disk(error);
    let mut file = File::create(into).map_err(disk)?;
    let part = Part(into.into());
    let (mut hash, mut done, mut tries) = (Sha512::new(), 0, PAUSES.iter());
    progress.set(0, size);
    while done < size {
        let before = done;
        let news = connect(http.clone(), url.clone(), done);
        let end = receive(&news, progress, |news| {
            match news {
                News::From(at) if at == done => {}
                News::From(0) => {
                    (hash, done) = (Sha512::new(), 0);
                    file.set_len(0).and_then(|()| file.rewind()).map_err(disk)?;
                }
                News::From(at) => return Err(FetchError::Refused(format!("{url}: asked from {done}, got from {at}"))),
                News::Bytes(bytes) => {
                    done += bytes.len() as u64;
                    if done > size {
                        return Err(FetchError::Refused(format!("{url} is larger than the index says")));
                    }
                    hash.update(&bytes);
                    file.write_all(&bytes).map_err(disk)?;
                }
                News::End => {}
            }
            progress.set(done, size);
            Ok(())
        });
        match end {
            _ if progress.is_cancelled() => return Err(FetchError::Cancelled),
            Err(Broken::Good(error)) => return Err(error),
            Ok(()) if done == size => {}
            end => {
                let reason = match end {
                    Err(Broken::For(reason)) => reason,
                    _ => format!("it ended after {done} of {size} bytes"),
                };
                if done >= before + ENOUGH {
                    tries = PAUSES.iter();
                }
                let Some(pause) = tries.next() else { return Err(FetchError::Offline(reason)) };
                tracing::info!(%url, done, reason, "the download goes on");
                let until = Instant::now() + *pause;
                while Instant::now() < until {
                    if progress.is_cancelled() {
                        return Err(FetchError::Cancelled);
                    }
                    std::thread::sleep(LOOK.min(until.saturating_duration_since(Instant::now())));
                }
            }
        }
    }
    let found: String = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    if found != sha512 {
        return Err(FetchError::Refused(format!("{url} is not the file the index names")));
    }
    Ok(part)
}

/// Hands on what comes, until its end or the user's.
fn receive(
    news: &Receiver<Result<News, Broken>>,
    progress: &Progress,
    mut take: impl FnMut(News) -> Result<(), FetchError>,
) -> Result<(), Broken> {
    let mut last = Instant::now();
    loop {
        match news.recv_timeout(LOOK) {
            _ if progress.is_cancelled() => return Err(Broken::Good(FetchError::Cancelled)),
            Ok(Ok(News::End)) => return Ok(()),
            Ok(Ok(news)) => take(news).map_err(Broken::Good)?,
            Ok(Err(broken)) => return Err(broken),
            Err(RecvTimeoutError::Disconnected) => return Err(Broken::For("the connection's thread ended".into())),
            Err(RecvTimeoutError::Timeout) if last.elapsed() < STANDSTILL => continue,
            Err(RecvTimeoutError::Timeout) => return Err(Broken::For("nothing arrives any more".into())),
        }
        last = Instant::now();
    }
}

/// On a thread of its own, as a read that waits can't be ended from outside.
/// The thread ends with its next byte, or when the network gives up.
fn connect(http: Arc<dyn Http>, url: Url, from: u64) -> Receiver<Result<News, Broken>> {
    let (sender, receiver) = sync_channel(16);
    let failed = sender.clone();
    let work = move || {
        let read = || -> Result<(), Broken> {
            let (at, mut body) = open(&*http, url, from)?;
            let tell = |news| sender.send(Ok(news)).map_err(|_| Broken::For("nobody listens".into()));
            tell(News::From(at))?;
            loop {
                let mut bytes = vec![0; 64 << 10];
                match body.read(&mut bytes) {
                    Ok(0) => return tell(News::End),
                    Ok(read) => bytes.truncate(read),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(Broken::For(error.to_string())),
                }
                tell(News::Bytes(bytes))?;
            }
        };
        if let Err(broken) = read() {
            let _ = sender.send(Err(broken));
        }
    };
    if let Err(error) = std::thread::Builder::new().name("plugin-download".into()).spawn(work) {
        let _ = failed.send(Err(Broken::For(error.to_string())));
    }
    receiver
}

/// Where the answer begins, and what it says from there.
fn open(http: &dyn Http, mut url: Url, from: u64) -> Result<(u64, Box<dyn Read + Send>), Broken> {
    let offline = |detail: String| Broken::Good(FetchError::Offline(detail));
    for _ in 0..5 {
        if url.scheme() != "https" {
            return Err(Broken::Good(FetchError::Refused(format!("{url} is not HTTPS"))));
        }
        let mut headers = vec![("accept-encoding".to_string(), "identity".to_string())];
        headers.extend((from > 0).then(|| ("range".into(), format!("bytes={from}-"))));
        let request = Request { url: url.clone(), post: false, headers, body: String::new(), limit: u64::MAX };
        let answer = http.open(&request).map_err(|error| Broken::For(error.to_string()))?;
        let header = |wanted: &str| answer.headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(wanted));
        match (answer.status, header("location")) {
            (300..400, Some((_, location))) => url = url.join(location).map_err(|error| offline(error.to_string()))?,
            (200, _) => return Ok((0, answer.body)),
            (206, _) => {
                let range = header("content-range").and_then(|(_, range)| range.strip_prefix("bytes "));
                let at = range.and_then(|range| range.split_once('-')?.0.parse().ok());
                return Ok((at.ok_or_else(|| offline(format!("{url}: a part of it, and not which")))?, answer.body));
            }
            (status @ (408 | 429 | 500..), _) => return Err(Broken::For(format!("{url}: HTTP {status}"))),
            (status, _) => return Err(offline(format!("{url}: HTTP {status}"))),
        }
    }
    Err(offline("too many redirects".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostError;
    use crate::native::{Opened, Response};
    use std::sync::Mutex;

    /// Sends three bytes of six, and then nothing until the other end is gone.
    #[derive(Default)]
    struct Stands(Mutex<Vec<usize>>);
    struct Body(Option<&'static [u8]>, bool);

    impl Read for Body {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            let Some(bytes) = self.0.take() else {
                if self.1 {
                    std::thread::sleep(Duration::from_secs(2));
                }
                return Ok(0);
            };
            into[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    impl Http for Stands {
        fn send(&self, _: &Request) -> Result<Response, HostError> {
            unreachable!("a large file is not read in one go")
        }
        fn open(&self, request: &Request) -> Result<Opened, HostError> {
            let first = !request.headers.iter().any(|(name, _)| name == "range");
            self.0.lock().unwrap().push(request.headers.len());
            let (status, bytes): (_, &[u8]) = if first { (200, b"abc") } else { (206, b"def") };
            let headers = vec![("content-range".into(), "bytes 3-5/6".into())];
            Ok(Opened { status, headers, body: Box::new(Body(Some(bytes), first)) })
        }
    }

    #[test]
    fn a_standstill_counts_as_broken() {
        let (folder, server) = (tempfile::tempdir().unwrap(), Arc::new(Stands::default()));
        let (path, hash) = (folder.path().join("a.part"), crate::signing::sha512(b"abcdef"));
        let (url, began) = (Url::parse("https://example.org/a").unwrap(), Instant::now());
        let part = download(&(server.clone() as _), &url, &path, (6, &hash), &Progress::default()).unwrap();
        assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdef");
        assert_eq!(server.0.lock().unwrap().len(), 2);
        drop(part);
        assert!(!path.exists());
    }
}
