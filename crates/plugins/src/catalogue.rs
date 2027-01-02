//! What can be installed: one signed index per channel. Each version of a plugin
//! is a release of its own in the plugins' repository: the package, and beside
//! it the pictures, so that showing what there is needs no package.

use crate::download::{Part, Progress, download};
use crate::locale::Localized;
use crate::manifest::{Api, Channel, Declared, Source, is_id};
use crate::native::{Http, Request};
use crate::signing::{Keys, MAX_INDEX, MAX_PACKAGE, Subject, sha512};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Where releases are: `<base>/index-<channel>/index.sctindex`, and for a version
/// `<base>/<id>-<version>/<file>`.
pub const BASE: &str = "https://github.com/StarCitizenToolBox/plugins/releases/download";

/// The index of a channel, from the base.
pub fn index_path(channel: Channel) -> String {
    format!("index-{}/index.sctindex", channel.name())
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Catalogue {
    /// See [`Subject::Index`].
    #[serde(skip)]
    pub serial: u64,
    /// In seconds since 1970.
    #[serde(skip)]
    pub expires: u64,
    /// Several of a plugin: the last version for each interface, so that an
    /// older app still gets the last one it can run.
    #[serde(deserialize_with = "readable")]
    pub plugins: Vec<Release>,
}

/// Leaves out what is written for later apps in a way this one can't read.
fn readable<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Release>, D::Error> {
    let entries = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let read = |entry| serde_json::from_value(entry).inspect_err(|error| tracing::warn!(%error, "index entry")).ok();
    Ok(entries.into_iter().filter_map(read).collect())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub id: String,
    pub version: Version,
    pub api: Api,
    pub name: Localized,
    pub description: Localized,
    pub author: String,
    pub icon: String,
    pub source: Source,
    /// With its release, like those of the pictures: `<id>-<version>/<id>.sctplug`.
    pub file: String,
    /// In hexadecimal.
    pub sha512: String,
    pub size: u64,
    #[serde(default)]
    pub capabilities: Vec<Declared>,
    #[serde(default)]
    pub platforms: Vec<String>,
    /// For the page where it is offered.
    pub icon_file: Picture,
    pub screenshot: Picture,
}

/// A picture beside the package.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Picture {
    pub file: String,
    /// In hexadecimal.
    pub sha512: String,
}

impl Picture {
    pub fn fetch(&self, http: &dyn Http, base: &str) -> Result<Vec<u8>, FetchError> {
        let content = found(ask(http, base, &self.file, MAX_PICTURE)?)?;
        let same = sha512(&content) == self.sha512;
        let other = || FetchError::Refused(format!("{} is not the file the index names", self.file));
        if same { Ok(content) } else { Err(other()) }
    }
}

const MAX_PICTURE: usize = 10 << 20;

#[derive(Debug)]
pub enum FetchError {
    Offline(String),
    /// It arrived, and is not what it should be.
    Refused(String),
    /// The index is too old to go by, or the computer's clock is wrong.
    Expired,
    Disk(std::io::Error),
    /// By the user.
    Cancelled,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline(detail) | Self::Refused(detail) => f.write_str(detail),
            Self::Expired => f.write_str("the index has expired"),
            Self::Disk(error) => error.fmt(f),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for FetchError {}

/// How long the index may be missing while the CI puts a new one in its place.
const SWAP: Duration = Duration::from_secs(3);

fn found((url, status, body): (Url, u16, Vec<u8>)) -> Result<Vec<u8>, FetchError> {
    if status == 200 { Ok(body) } else { Err(FetchError::Offline(format!("{url}: HTTP {status}"))) }
}

/// Where a file of a release is.
fn place(base: &str, file: &str) -> Result<Url, FetchError> {
    Url::parse(&format!("{base}/{file}")).map_err(|error| FetchError::Offline(error.to_string()))
}

/// What the server has to say to it, and who said it. Redirects lead anywhere
/// over HTTPS: what counts is the signature.
fn ask(http: &dyn Http, base: &str, file: &str, limit: usize) -> Result<(Url, u16, Vec<u8>), FetchError> {
    let offline = |error: &dyn std::fmt::Display| FetchError::Offline(error.to_string());
    let mut url = place(base, file)?;
    for _ in 0..5 {
        if url.scheme() != "https" {
            return Err(FetchError::Refused(format!("{url} is not HTTPS")));
        }
        let (headers, body, limit) = (Vec::new(), String::new(), limit as u64);
        let request = Request { url: url.clone(), post: false, headers, body, limit };
        let answer = http.send(&request).map_err(|error| offline(&error))?;
        let location = answer.headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("location"));
        match (answer.status, location) {
            (300..400, Some((_, location))) => url = url.join(location).map_err(|error| offline(&error))?,
            (status, _) => return Ok((url, status, answer.body)),
        }
    }
    Err(FetchError::Offline("too many redirects".into()))
}

impl Catalogue {
    /// `now` in seconds since 1970. Blocks, also for a pause when there is no
    /// index at first.
    pub fn fetch(http: &dyn Http, base: &str, channel: Channel, keys: &Keys, now: u64) -> Result<Self, FetchError> {
        let path = index_path(channel);
        let mut answer = ask(http, base, &path, MAX_INDEX)?;
        if answer.1 == 404 {
            std::thread::sleep(SWAP);
            answer = ask(http, base, &path, MAX_INDEX)?;
        }
        let file = found(answer)?;
        let refused = |error: &dyn std::fmt::Display| FetchError::Refused(error.to_string());
        let (subject, json) = keys.open(&file).map_err(|error| refused(&error))?;
        let Subject::Index { channel: signed, serial, expires } = subject else {
            return Err(refused(&"this is no index"));
        };
        if signed != channel {
            return Err(refused(&"the index is another channel's"));
        }
        if expires < now {
            return Err(FetchError::Expired);
        }
        let mut catalogue: Self = serde_json::from_slice(json).map_err(|error| refused(&error))?;
        (catalogue.serial, catalogue.expires) = (serial, expires);
        let plain = |release: &Release| {
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+');
            let name = |file: &str| !file.is_empty() && file.chars().all(plain) && !file.starts_with('.');
            // Of this version and no other. Signed again with another key it
            // has one more release: `<id>-<version>_<key>`.
            let own = format!("{}-{}", release.id, release.version);
            let is_own = |tag: &str| {
                tag.strip_prefix(&own).is_some_and(|rest| rest.is_empty() || rest.strip_prefix('_').is_some_and(name))
            };
            let here = |path: &str| path.split_once('/').is_some_and(|(tag, file)| is_own(tag) && name(file));
            let pictures = [&release.icon_file, &release.screenshot];
            // The hash is the name of its copy here.
            let hash = |hash: &str| hash.len() == 128 && hash.bytes().all(|c| c.is_ascii_hexdigit());
            is_id(&release.id)
                && here(&release.file)
                && pictures.iter().all(|picture| here(&picture.file) && hash(&picture.sha512))
        };
        if let Some(release) = catalogue.plugins.iter().find(|release| !plain(release)) {
            return Err(refused(&format!("bad entry {:?}", release.id)));
        }
        Ok(catalogue)
    }
}

/// An index that isn't renewed by then is not renewed any more: a schedule of
/// the plugins' repository has stopped.
const ENDS_SOON: u64 = 30 * 86_400;

impl Catalogue {
    /// The days an index still counts, once those are few.
    pub(crate) fn ends_in(&self, now: u64) -> Option<u64> {
        let left = self.expires.saturating_sub(now);
        (left <= ENDS_SOON).then_some(left / 86_400)
    }

    /// The last version of a plugin that runs here; when none does, the last
    /// one, which says why.
    pub fn best(&self, id: &str) -> Option<&Release> {
        let fits = |release: &Release| release.runs_here() && release.api.check().is_ok();
        let of = self.plugins.iter().filter(|release| release.id == id);
        of.max_by(|a, b| fits(a).cmp(&fits(b)).then_with(|| a.version.cmp(&b.version)))
    }

    /// The best of each plugin, in the order of the index.
    pub fn all(&self) -> Vec<&Release> {
        let mut seen = std::collections::BTreeSet::new();
        self.plugins
            .iter()
            .filter(|release| seen.insert(&release.id))
            .filter_map(|first| self.best(&first.id))
            .collect()
    }
}

impl Release {
    /// The package, as the file `into`.
    pub(crate) fn fetch(
        &self,
        http: &Arc<dyn Http>,
        base: &str,
        into: &Path,
        progress: &Progress,
    ) -> Result<Part, FetchError> {
        if self.size > MAX_PACKAGE {
            return Err(FetchError::Refused(format!("{} has {} bytes, which is too much", self.file, self.size)));
        }
        download(http, &place(base, &self.file)?, into, (self.size, &self.sha512), progress)
    }

    pub fn runs_here(&self) -> bool {
        self.platforms.is_empty() || self.platforms.iter().any(|platform| platform == std::env::consts::OS)
    }
}
