//! A file from a web address, over several connections.

use crate::{Error, Status};
use mdm_engine::download::State;
use mdm_engine::limiter::Limiter;
use mdm_engine::{Destination, Download, Options, Request};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;

/// A speed is measured over at least this long.
const MEASURE: Duration = Duration::from_millis(900);

pub struct Http {
    download: Download,
    seen: (Instant, u64),
    speed: u64,
}

pub struct Now {
    pub status: Status,
    pub done: u64,
    pub total: Option<u64>,
    pub speed: u64,
    pub error: Option<String>,
}

pub fn parse(url: &str) -> Result<Url, Error> {
    let url = Url::parse(url).map_err(|_| Error::NotAnAddress)?;
    if matches!(url.scheme(), "http" | "https") { Ok(url) } else { Err(Error::NotAnAddress) }
}

/// The names of the unfinished file and of the note on what it has, beside
/// where the file will be.
pub fn leftovers(file: &Path) -> [std::path::PathBuf; 2] {
    [mdm_engine::naming::part_path(file), mdm_engine::state::state_path(file)]
}

impl Http {
    /// Goes on with what an earlier run left. Call inside a Tokio runtime.
    pub fn start(url: Url, file: &Path, done: u64, limit: Arc<Limiter>) -> Self {
        let options = Options {
            user_agent: concat!("SCToolBox/", env!("CARGO_PKG_VERSION")).into(),
            automatic_agent: false,
            global: Some(limit),
            ..Options::default()
        };
        let request = Request { url, headers: Default::default(), dest: Destination::File(file.into()) };
        let state = mdm_engine::state::state_path(file);
        let download = Download::resume_or_start(state, request, options, None, done);
        Self { download, seen: (Instant::now(), done), speed: 0 }
    }

    pub fn now(&mut self) -> Now {
        let snapshot = self.download.snapshot();
        let status = match snapshot.state {
            State::Verifying => Status::Checking,
            State::Done => Status::Finished,
            State::Failed => Status::Error,
            State::Cancelled | State::Stopping => Status::Paused,
            State::Probing | State::Downloading | State::Merging | State::Completing => Status::Live,
        };
        let (at, before) = self.seen;
        let past = at.elapsed();
        if past >= MEASURE {
            let bytes = snapshot.downloaded.saturating_sub(before);
            self.speed = (bytes as f64 / past.as_secs_f64()) as u64;
            self.seen = (Instant::now(), snapshot.downloaded);
        }
        Now {
            speed: if status == Status::Live { self.speed } else { 0 },
            status,
            done: snapshot.downloaded,
            total: snapshot.size,
            error: snapshot.error,
        }
    }

    /// Returns once everything that came is on disk.
    pub async fn stop(self) {
        self.download.cancel();
        // The outcome is "cancelled", or that it was finished already.
        let _ = self.download.wait().await;
    }
}
