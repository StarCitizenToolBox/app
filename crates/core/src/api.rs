//! The project's servers: plain calls that block until the answer is there or
//! time runs out, for a worker thread.

use crate::files;
use crate::launcher;
use crate::localization::{Extension, InputMethod, Language, Version, read_archive};
use crate::news::{Block, markdown};
use crate::web;
use anyhow::{Context, Result, ensure};
use sctoolbox_web::Rule;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;
use ureq::Agent;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

const GIT_HOST: &str = "https://git.scbox.xkeyc.cn";
const NEWS_HOST: &str = "https://scbox.citizenwiki.cn";
const STATUS_HOST: &str = "https://status.robertsspaceindustries.com";
pub(crate) const COUNT_HOST: &str = "https://scbox.org";
/// DNS over HTTPS, by address: it has to work when names don't.
const DNS: &str = "https://223.6.6.6/resolve";
/// Their TXT records list the hosts in use. Each comes with a path every one
/// of them has.
const GIT_HOSTS: (&str, &str) = ("git.dns.scbox.org", "/SCToolBox/Api/raw/branch/main/sc_doctor/version.json");
const NEWS_HOSTS: (&str, &str) = ("news.dns.scbox.org", "/api/latest");

/// For answers of a few kilobytes.
const TIMEOUT: Duration = Duration::from_secs(20);
/// For a whole translation.
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(180);
/// No answer is larger: a translation is some 10 MB.
const MAX_SIZE: u64 = 256 << 20;
const MAX_PICTURE: u64 = 16 << 20;
/// For a new version of this app on a slow line, and the most it may have.
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const MAX_INSTALLER: u64 = 1 << 30;

/// The hosts to ask. Other ones are for tests.
#[derive(Debug, Clone)]
pub struct Hosts {
    pub git: String,
    pub news: String,
    pub status: String,
    pub dns: String,
}

impl Default for Hosts {
    fn default() -> Self {
        Self { git: GIT_HOST.into(), news: NEWS_HOST.into(), status: STATUS_HOST.into(), dns: DNS.into() }
    }
}

#[derive(Debug, Clone)]
pub struct Api {
    agent: Agent,
    hosts: Hosts,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppVersion {
    pub last_version: String,
    pub last_version_code: u32,
    /// Older ones have to update.
    pub min_version_code: u32,
    /// The same for the Microsoft Store's edition.
    #[serde(rename = "MSE_lastVersion")]
    pub store_version: String,
    #[serde(rename = "MSE_minVersionCode")]
    pub store_min_version_code: u32,
    /// The game's data file, to download directly.
    pub p4k_download_url: Option<String>,
    #[serde(rename = "game_channels")]
    pub game_channels: Vec<String>,
}

/// The page of a version.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Release {
    /// Markdown.
    pub body: String,
    pub html_url: String,
    pub assets: Vec<Asset>,
}

/// A file of a release.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
}

/// The program that installs a version.
#[derive(Debug, Clone, PartialEq)]
pub struct Installer {
    /// Where it may be had, the preferred place first.
    pub urls: Vec<String>,
    pub size: u64,
}

impl Release {
    /// As v3 finds it: the file named `…SETUP.exe`. A link in the notes whose
    /// text ends with `_SETUP.exe` leads to a copy that costs less.
    pub fn installer(&self) -> Option<Installer> {
        let asset = self.assets.iter().find(|asset| asset.name.ends_with("SETUP.exe"))?;
        let links = self.body.split("](").collect::<Vec<_>>();
        let copy = links.windows(2).find_map(|pair| {
            pair[0].trim_end().ends_with("_SETUP.exe").then(|| pair[1].split([')', ' ']).next()).flatten()
        });
        let urls = copy.into_iter().chain([asset.browser_download_url.as_str()]);
        let urls: Vec<_> = urls.filter(|url| url.starts_with("https://")).map(str::to_owned).collect();
        (!urls.is_empty()).then_some(Installer { urls, size: asset.size })
    }
}

/// A total of the usage count.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Usage {
    /// `launch`, `firstLaunch`, `install_localization`, …
    #[serde(rename = "Type")]
    pub kind: String,
    pub count: u64,
}

/// An announcement.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Placard {
    pub enable: bool,
    pub version: String,
    pub title: String,
    pub content: String,
    pub link: Option<String>,
    /// `doc`: the link is a text in Markdown, to be read here.
    pub link_type: String,
    /// Comes back after it was closed.
    pub always_show: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Festival {
    pub name: String,
    /// Milliseconds since 1970.
    pub time: i64,
    #[serde(default)]
    pub icon: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Torrent {
    pub name: String,
    pub url: String,
    #[serde(default, rename = "update_at")]
    pub updated: String,
    /// The version it has.
    #[serde(default)]
    pub info: String,
}

/// One of the game's servers.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ServerStatus {
    pub name: String,
    /// `operational`, `degraded`, `partial`, `major`, `maintenance`.
    pub status: String,
}

/// A post, or a video with its picture.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Article {
    pub title: String,
    pub link: String,
    pub author: String,
    /// What kind it is.
    pub tag: String,
    /// ISO 8601.
    #[serde(rename = "pubDate")]
    pub published: String,
    /// HTML.
    pub description: String,
    /// The whole text in parts, where there is more than that.
    pub detailed_description: Vec<String>,
}

/// What the community made, latest first.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct News {
    pub videos: Vec<Article>,
    pub articles: Vec<Article>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ExtensionInfo {
    pub file: String,
    #[serde(default)]
    pub version: String,
    name: Option<String>,
}

impl ExtensionInfo {
    pub fn name(&self) -> &str {
        let name = self.name.as_deref().filter(|name| !name.is_empty());
        name.unwrap_or_else(|| self.file.strip_suffix(".ini").unwrap_or(&self.file))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct InputMethodInfo {
    pub file: String,
    #[serde(default)]
    pub version: String,
}

/// Per language, and a switch for all.
#[derive(Deserialize)]
struct Index<T> {
    #[serde(default)]
    enable: bool,
    #[serde(default = "HashMap::new")]
    languages: HashMap<String, T>,
}

impl<T> Index<T> {
    fn take(mut self, language: Language) -> Option<T> {
        self.languages.remove(language.id()).filter(|_| self.enable)
    }
}

impl Api {
    /// With `internal_dns`, names are looked up over HTTPS, not by the system.
    pub fn new(hosts: Hosts, internal_dns: bool) -> Self {
        let system = agent(DefaultResolver::default());
        let agent = if internal_dns { agent(HttpsResolver { agent: system, dns: hosts.dns.clone() }) } else { system };
        Self { agent, hosts }
    }

    /// Switches to the fastest of the hosts in use; where none answers, the
    /// one built in stays. Returns whether the project's own did.
    pub fn discover_hosts(&mut self) -> bool {
        let (git, news) = std::thread::scope(|scope| {
            let news = scope.spawn(|| self.fastest(NEWS_HOSTS));
            (self.fastest(GIT_HOSTS), news.join().ok().flatten())
        });
        let found = git.is_some();
        self.hosts.git = git.unwrap_or_else(|| self.hosts.git.clone());
        self.hosts.news = news.unwrap_or_else(|| self.hosts.news.clone());
        tracing::info!(self.hosts.git, self.hosts.news, "hosts");
        found
    }

    /// Of the hosts in the TXT record of `name`, the first to answer.
    fn fastest(&self, (name, path): (&str, &str)) -> Option<String> {
        let lists = lookup(&self.agent, &self.hosts.dns, name, "TXT").unwrap_or_else(|error| {
            tracing::warn!("no list of hosts: {error:#}");
            Vec::new()
        });
        let (sender, answers) = mpsc::channel();
        let hosts = lists.iter().flat_map(|list| list.split(',')).map(|host| host.trim().trim_end_matches('/'));
        for host in hosts.filter(|host| host.starts_with("http")).map(str::to_owned) {
            let (request, sender) = (self.agent.head(format!("{host}{path}")), sender.clone());
            std::thread::spawn(move || {
                if request.call().is_ok_and(|answer| answer.status() == 200) {
                    // Nobody waits for the slower ones.
                    let _ = sender.send(host);
                }
            });
        }
        drop(sender);
        answers.recv().ok()
    }

    pub fn app_version(&self) -> Result<AppVersion> {
        self.repo_json("sc_doctor/version.json")
    }

    /// The version called so, like `V3.4.1`.
    pub fn release(&self, name: &str) -> Result<Release> {
        self.json(&format!("{}/api/v1/repos/SCToolBox/Release/releases/tags/{name}", self.hosts.git))
    }

    /// Puts the installer at `path`; `progress` hears how many of its bytes are
    /// there. Only a whole one is kept.
    pub fn installer(&self, installer: &Installer, path: &Path, mut progress: impl FnMut(u64)) -> Result<()> {
        let mut last = Err(anyhow::anyhow!("nowhere to get the installer"));
        for url in &installer.urls {
            last = self.installer_from(url, installer.size, path, &mut progress);
            match &last {
                Ok(()) => break,
                Err(error) => tracing::warn!("no installer from {url}: {error:#}"),
            }
        }
        last
    }

    fn installer_from(&self, url: &str, size: u64, path: &Path, progress: &mut dyn FnMut(u64)) -> Result<()> {
        let request = self.agent.get(url).config().timeout_global(Some(INSTALLER_TIMEOUT)).build();
        let mut answer = request.call().with_context(|| format!("loading {url}"))?;
        let folder = path.parent().context("a file without a folder")?;
        std::fs::create_dir_all(folder)?;
        let mut file = tempfile::NamedTempFile::new_in(folder)?;
        let mut body = answer.body_mut().with_config().limit(MAX_INSTALLER).reader();
        let done = copy(&mut body, &mut file, progress).with_context(|| format!("loading {url}"))?;
        ensure!(done == size, "{done} bytes instead of {size}");
        let mut start = [0; 2];
        std::fs::File::open(file.path())?.read_exact(&mut start)?;
        ensure!(start == *b"MZ", "not a program");
        file.persist(path)?;
        Ok(())
    }

    pub fn placard(&self) -> Result<Placard> {
        self.repo_json("sc_doctor/placard.json")
    }

    pub fn festivals(&self) -> Result<Vec<Festival>> {
        self.repo_json("sc_doctor/countdown.json")
    }

    pub fn torrents(&self) -> Result<Vec<Torrent>> {
        self.repo_json("sc_doctor/torrent.json")
    }

    /// The `.torrent` file itself.
    pub fn torrent(&self, torrent: &Torrent) -> Result<Vec<u8>> {
        bytes(&self.agent, &torrent.url)
    }

    pub fn trackers(&self) -> Result<Vec<String>> {
        let text = self.repo_text("sc_doctor/tracker.list")?;
        let trackers = text.split(|c: char| c == ',' || c.is_whitespace());
        Ok(trackers.filter(|url| url.contains("://")).map(str::to_owned).collect())
    }

    pub fn server_status(&self) -> Result<Vec<ServerStatus>> {
        #[derive(Deserialize)]
        struct Status {
            systems: Vec<ServerStatus>,
        }
        Ok(self.json::<Status>(&format!("{}/index.json", self.hosts.status))?.systems)
    }

    pub fn news(&self) -> Result<News> {
        self.json(&format!("{}/api/latest", self.hosts.news))
    }

    /// What an announcement leads to.
    pub fn document(&self, url: &str) -> Result<Vec<Block>> {
        Ok(markdown(&self.text(url)?))
    }

    /// The file of a picture in the news.
    pub fn picture(&self, url: &str) -> Result<Vec<u8>> {
        let mut answer = self.agent.get(url).call().with_context(|| format!("loading {url}"))?;
        answer.body_mut().with_config().limit(MAX_PICTURE).read_to_vec().with_context(|| format!("loading {url}"))
    }

    /// How often players did what, over all versions.
    pub fn usage(&self) -> Result<Vec<Usage>> {
        #[derive(Deserialize)]
        struct Answer {
            total: Vec<Usage>,
        }
        Ok(self.json::<Answer>(&format!("{COUNT_HOST}/analytics"))?.total)
    }

    /// Every published translation into `language`.
    pub fn translations(&self, language: Language) -> Result<Vec<Version>> {
        self.repo_json(&format!("localizations/{}.json", language.id()))
    }

    /// The same, kept in `cache`; from there, and `true`, while the server
    /// can't be reached.
    pub fn translations_or_kept(&self, language: Language, cache: &Path) -> Result<(Vec<Version>, bool)> {
        let kept = cache.join(format!("{}.json", language.id()));
        let loaded = || -> Result<Vec<Version>> {
            let text = self.repo_text(&format!("localizations/{}.json", language.id()))?;
            let versions = serde_json::from_str(&text).context("reading the list of translations")?;
            if let Err(error) = files::write_atomic(&kept, text.as_bytes()) {
                tracing::warn!("the list of translations is not kept: {error:#}");
            }
            Ok(versions)
        };
        loaded().map(|versions| (versions, false)).or_else(|error| {
            let text = files::read_text(&kept).ok().flatten();
            let versions = text.and_then(|text| serde_json::from_str(&text).ok());
            versions.map(|versions| (versions, true)).ok_or(error)
        })
    }

    /// Whether [`Api::translation`] needs no download.
    pub fn has_translation(name: &str, cache: &Path) -> bool {
        plain_name(name).is_ok_and(|name| cache.join(format!("{name}.sclang")).exists())
    }

    /// Empty while they are switched off.
    pub fn extensions(&self, language: Language) -> Result<Vec<ExtensionInfo>> {
        let index: Index<Vec<ExtensionInfo>> = self.repo_json("localizations/extension/index.json")?;
        Ok(index.take(language).unwrap_or_default())
    }

    /// `None` while it is switched off.
    pub fn input_method(&self, language: Language) -> Result<Option<InputMethodInfo>> {
        Ok(self.repo_json::<Index<InputMethodInfo>>("input_method/index.json")?.take(language))
    }

    /// The extension's text, from `cache` when that has this version.
    pub fn extension(&self, info: &ExtensionInfo, cache: &Path) -> Result<Extension> {
        let text = self.cached("localizations/extension", &info.file, &info.version, cache)?;
        Ok(Extension { file: info.file.clone(), version: info.version.clone(), text })
    }

    /// The input method's table, from `cache` when that has this version.
    pub fn input_method_table(&self, info: &InputMethodInfo, cache: &Path) -> Result<InputMethod> {
        let table = self.cached("input_method", &info.file, &info.version, cache)?;
        Ok(InputMethod { version: info.version.clone(), table })
    }

    /// The text of a translation, from `cache` when it is there. `progress`
    /// gets the bytes so far and, if known, of how many.
    pub fn translation(&self, name: &str, cache: &Path, progress: impl FnMut(u64, Option<u64>)) -> Result<String> {
        let path = cache.join(format!("{}.sclang", plain_name(name)?));
        self.archive("LocalizationData", name, &path, read_archive, progress)
    }

    /// The changed page for this version of the RSI Launcher, from `cache`
    /// when it is there. `None` while there is none for it.
    pub fn launcher_script(&self, version: &str, cache: &Path) -> Result<Option<String>> {
        let path = cache.join(format!("{}.tar.gz", plain_name(version)?));
        match self.archive("RSILauncherEnhance", version, &path, launcher::read_script, |_, _| ()) {
            Ok(script) => Ok(Some(script)),
            Err(error) if matches!(error.downcast_ref(), Some(ureq::Error::StatusCode(404))) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// What `read` finds in the archive of a repository's tag, which is kept
    /// at `path`.
    fn archive(
        &self,
        repo: &str,
        tag: &str,
        path: &Path,
        read: impl Fn(&Path) -> Result<String>,
        mut progress: impl FnMut(u64, Option<u64>),
    ) -> Result<String> {
        if path.exists() {
            match read(path) {
                Ok(text) => return Ok(text),
                Err(error) => tracing::warn!("loading {tag} again: {error:#}"),
            }
        }
        let url = format!("{}/SCToolBox/{repo}/archive/{}.tar.gz", self.hosts.git, encode(tag));
        let mut answer = self.agent.get(&url).config().timeout_global(Some(ARCHIVE_TIMEOUT)).build().call()?;
        let total = answer.body().content_length();
        let cache = path.parent().context("a file without a folder")?;
        std::fs::create_dir_all(cache)?;
        let mut file = tempfile::NamedTempFile::new_in(cache)?;
        let mut body = answer.body_mut().with_config().limit(MAX_SIZE).reader();
        copy(&mut body, &mut file, &mut |done| progress(done, total)).with_context(|| format!("loading {url}"))?;
        // Only what can be read is kept.
        let text = read(file.path()).with_context(|| format!("{tag} is damaged"))?;
        file.persist(path)?;
        Ok(text)
    }

    fn cached(&self, folder: &str, file: &str, version: &str, cache: &Path) -> Result<String> {
        let path: PathBuf = cache.join(folder).join(format!("{}@{}", plain_name(file)?, plain_name(version)?));
        if let Some(text) = files::read_text(&path)? {
            return Ok(text);
        }
        let text = self.repo_text(&format!("{folder}/{file}"))?;
        ensure!(!text.trim().is_empty(), "{file} is empty");
        files::write_atomic(&path, text.as_bytes())?;
        Ok(text)
    }

    /// The words for the web pages the community translates: to Chinese, there
    /// are no others. Each list is kept in `cache` until there is a newer one.
    pub fn web_words(&self, cache: &Path) -> Result<Vec<Rule>> {
        let folder = format!("{}/SCToolBox/ScWeb_Chinese_Translate/raw/branch/main/json/locales", self.hosts.git);
        let versions: HashMap<String, String> = self.json(&format!("{folder}/versions.json"))?;
        let list = |list: &web::List| -> Result<web::Words> {
            let version = versions.get(list.version).map_or("0", String::as_str);
            let path = cache.join("web").join(format!("{}@{}", list.file, plain_name(version)?));
            if let Some(words) = files::read_text(&path)?.and_then(|text| web::read(&text).ok()) {
                return Ok(words);
            }
            let text = self.text(&format!("{folder}/{}", list.file))?;
            let words = web::read(&text).with_context(|| format!("reading {}", list.file))?;
            files::write_atomic(&path, text.as_bytes())?;
            Ok(words)
        };
        let loaded = std::thread::scope(|scope| {
            let all = web::LISTS.each_ref().map(|one| scope.spawn(|| list(one)));
            all.map(|one| one.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a thread ended early"))))
        });
        let mut rules = vec![web::more()];
        for (list, words) in web::LISTS.iter().zip(loaded) {
            rules.push(list.rule(words?));
        }
        Ok(rules)
    }

    fn repo_text(&self, path: &str) -> Result<String> {
        self.text(&format!("{}/SCToolBox/api/raw/branch/main/{}", self.hosts.git, encode(path)))
    }

    fn repo_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        serde_json::from_str(&self.repo_text(path)?).with_context(|| format!("reading {path}"))
    }

    fn json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        serde_json::from_str(&self.text(url)?).with_context(|| format!("reading {url}"))
    }

    fn text(&self, url: &str) -> Result<String> {
        text(&self.agent, url)
    }
}

/// How many bytes there were.
fn copy(from: &mut impl Read, to: &mut impl Write, progress: &mut dyn FnMut(u64)) -> std::io::Result<u64> {
    let (mut buffer, mut done) = (vec![0; 64 << 10], 0);
    loop {
        let count = from.read(&mut buffer)?;
        if count == 0 {
            return Ok(done);
        }
        to.write_all(&buffer[..count])?;
        done += count as u64;
        progress(done);
    }
}

fn agent(resolver: impl Resolver) -> Agent {
    agent_within(TIMEOUT, resolver)
}

pub(crate) fn agent_within(time: Duration, resolver: impl Resolver) -> Agent {
    let config = Agent::config_builder()
        .timeout_connect(Some(time.min(Duration::from_secs(10))))
        .timeout_global(Some(time))
        // As the old app; a system proxy is in the way more often than not.
        .proxy(None)
        .user_agent(crate::edition::user_agent())
        .build();
    Agent::with_parts(config, DefaultConnector::default(), resolver)
}

fn text(agent: &Agent, url: &str) -> Result<String> {
    Ok(files::decode(&bytes(agent, url)?))
}

fn bytes(agent: &Agent, url: &str) -> Result<Vec<u8>> {
    let mut answer = agent.get(url).call().with_context(|| format!("loading {url}"))?;
    answer.body_mut().read_to_vec().with_context(|| format!("loading {url}"))
}

/// The records of a name.
pub(crate) fn lookup(agent: &Agent, dns: &str, name: &str, kind: &str) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Answers {
        #[serde(default, rename = "Answer")]
        answers: Vec<Record>,
    }
    #[derive(Deserialize)]
    struct Record {
        data: String,
    }
    let url = format!("{dns}?name={name}&type={kind}");
    // One of the servers only speaks JSON when told to.
    let mut answer = agent.get(&url).header("accept", "application/dns-json").call()?;
    let answers: Answers = serde_json::from_str(&answer.body_mut().read_to_string()?)?;
    Ok(answers.answers.into_iter().map(|record| record.data.trim().trim_matches('"').to_owned()).collect())
}

/// Every name is at this address.
#[derive(Debug)]
pub(crate) struct PinnedResolver(pub SocketAddr);

impl Resolver for PinnedResolver {
    fn resolve(&self, _: &Uri, _: &ureq::config::Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut addresses = self.empty();
        addresses.push(self.0);
        Ok(addresses)
    }
}

/// Looks names up over HTTPS, and asks the system when that fails.
#[derive(Debug)]
struct HttpsResolver {
    agent: Agent,
    dns: String,
}

impl Resolver for HttpsResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let system = DefaultResolver::default();
        let Some(host) = uri.host().filter(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().is_err()) else {
            return system.resolve(uri, config, timeout);
        };
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("http") { 80 } else { 443 });
        let records = lookup(&self.agent, &self.dns, host, "A").unwrap_or_default();
        let mut addresses = self.empty();
        // A CNAME's record is a name.
        for address in records.iter().filter_map(|record| record.parse::<IpAddr>().ok()).take(16) {
            addresses.push((address, port).into());
        }
        if addresses.is_empty() { system.resolve(uri, config, timeout) } else { Ok(addresses) }
    }
}

/// Names from the server become files here, and must not lead elsewhere.
fn plain_name(name: &str) -> Result<&str> {
    let plain = !name.contains(['/', '\\', ':']) && !name.starts_with('.');
    ensure!(plain, "{name:?} is no file name");
    Ok(name)
}

/// For a URL's path.
fn encode(path: &str) -> String {
    let byte = |byte: u8| match byte {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b'(' | b')' => {
            char::from(byte).to_string()
        }
        _ => format!("%{byte:02X}"),
    };
    path.bytes().map(byte).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localization::testing::write_archive;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const REPO: &str = "/SCToolBox/api/raw/branch/main";

    /// Answers by path, and notes what it was asked.
    struct Server {
        url: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        fn new(pages: Vec<(String, Vec<u8>)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (noted, own_url) = (requests.clone(), url.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    let head: Vec<String> = lines.map_while(Result::ok).take_while(|line| !line.is_empty()).collect();
                    let Some(path) = head.first().and_then(|line| line.split(' ').nth(1)) else { continue };
                    let page = pages.iter().find(|(page, _)| page == path);
                    noted.lock().unwrap().push(head.join("\n"));
                    let (status, body) = page.map_or((404, Vec::new()), |(_, body)| {
                        let text = String::from_utf8(body.clone());
                        (200, text.map_or_else(|e| e.into_bytes(), |text| text.replace("$URL", &own_url).into_bytes()))
                    });
                    let length = body.len();
                    let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
                    let _ = stream.write_all(&[head.as_bytes(), &body].concat());
                }
            });
            Self { url, requests }
        }

        fn repo(pages: &[(&str, &str)]) -> Self {
            Self::new(pages.iter().map(|(path, body)| (format!("{REPO}/{path}"), body.as_bytes().to_vec())).collect())
        }

        fn api(&self) -> Api {
            let (url, dns) = (|| self.url.clone(), format!("{}/resolve", self.url));
            let hosts = Hosts { git: url(), news: url(), status: url(), dns };
            Api::new(hosts, false)
        }

        fn count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    #[test]
    fn reads_what_the_servers_send() {
        let server = Server::repo(&[
            (
                "sc_doctor/version.json",
                r#"{"lastVersion":"V3.4.1","lastVersionCode":88,"minVersionCode":58,"MSE_lastVersion":"V3.4.0",
                "p4kDownloadUrl":"https://p4k/Data.p4k","activityColors":{},"game_channels":["LIVE","PTU"]}"#,
            ),
            (
                "sc_doctor/placard.json",
                r#"{"version":"37c7","title":"T","content":"C","link":"https://x/","link_type":"external","always_show":true,"enable":true}"#,
            ),
            ("sc_doctor/countdown.json", r#"[{"name":"Luminalia","time":1765555200000,"icon":"luminalia.png"}]"#),
            (
                "sc_doctor/torrent.json",
                r#"[{"name":"Data.p4k","update_at":"2026-12-27 18:12","url":"https://x/Data.p4k.torrent","info":"5.0.0"}]"#,
            ),
            ("sc_doctor/tracker.list", "http://a:80/announce,udp://b:1/announce,\nhttps://c/announce\n"),
            (
                "localizations/chinese_(simplified).json",
                r#"[{"enable":true,"versionName":"5.0(PU)_CN_V1","updateAt":"","info":"","game_channel":"PU","note":""}]"#,
            ),
        ]);
        let api = server.api();
        let version = api.app_version().unwrap();
        assert_eq!((version.last_version_code, version.game_channels.len()), (88, 2));
        assert_eq!(version.p4k_download_url.as_deref(), Some("https://p4k/Data.p4k"));
        assert!(api.placard().unwrap().always_show);
        assert_eq!(api.festivals().unwrap()[0].time, 1_765_555_200_000);
        assert_eq!(api.torrents().unwrap()[0].info, "5.0.0");
        assert_eq!(api.trackers().unwrap(), ["http://a:80/announce", "udp://b:1/announce", "https://c/announce"]);
        assert_eq!(api.translations(Language::Simplified).unwrap()[0].name, "5.0(PU)_CN_V1");
        let error = format!("{:#}", api.translations(Language::Traditional).unwrap_err());
        assert!(error.contains("404"), "{error}");
        // Nothing about the player goes out.
        let head = server.requests.lock().unwrap()[0].to_lowercase();
        let names: Vec<_> = head.lines().skip(1).filter_map(|line| Some(line.split_once(':')?.0)).collect();
        assert!(names.iter().all(|name| ["host", "user-agent", "accept", "accept-encoding"].contains(name)), "{head}");
    }

    #[test]
    fn the_installer_is_the_releases_own_or_a_cheaper_copy() {
        let release = |body: &str, name: &str| Release {
            body: body.into(),
            assets: vec![
                Asset { name: "SHA256SUMS.txt".into(), ..Asset::default() },
                Asset { name: name.into(), size: 7, browser_download_url: "https://git/a.exe".into() },
            ],
            ..Release::default()
        };
        let urls = |release: Release| release.installer().map(|installer| installer.urls);
        let own = vec!["https://git/a.exe".to_owned()];
        // v3.4.1's notes: other links, also to a file of that name.
        let notes = "[![image](https://x/a)](https://y)\n下载1： [SETUP.exe](https://cdn/V3.4.1_SETUP.exe)";
        assert_eq!(urls(release(notes, "V3.4.1_SETUP.exe")), Some(own.clone()));
        assert_eq!(urls(release("[V4_SETUP.exe](http://cdn/b.exe)", "V4_SETUP.exe")), Some(own.clone()));
        let both = vec!["https://cdn/b.exe".to_owned(), own[0].clone()];
        assert_eq!(urls(release("分流 [V4_SETUP.exe](https://cdn/b.exe) 。", "V4_SETUP.exe")), Some(both));
        assert_eq!(urls(release("", "V4.zip")), None);
    }

    #[test]
    fn only_a_whole_installer_is_kept() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("update/V4_SETUP.exe");
        let files = [("/short", &b"MZ12"[..]), ("/page", b"<html>!"), ("/whole", b"MZ12345")];
        let server = Server::new(files.map(|(path, file)| (path.into(), file.to_vec())).to_vec());
        let api = server.api();
        let from = |names: &[&str]| Installer {
            urls: names.iter().map(|name| format!("{}/{name}", api.hosts.git)).collect(),
            size: 7,
        };
        for wrong in [&["short"][..], &["page"], &["missing"], &[]] {
            assert!(api.installer(&from(wrong), &path, |_| ()).is_err());
            assert!(!path.exists());
        }
        let mut told = Vec::new();
        api.installer(&from(&["missing", "short", "whole"]), &path, |done| told.push(done)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"MZ12345");
        assert_eq!(told.last(), Some(&7));
        // Nothing half is left beside it.
        assert_eq!(std::fs::read_dir(folder.path().join("update")).unwrap().count(), 1);
    }

    #[test]
    fn server_status_and_news() {
        let json = "\n\n{\"is\":\"index\",\"systems\":[{\"name\":\"Platform\",\"status\":\"operational\",\"unresolvedIssues\":[]}]}";
        let news = br#"{"videos":[{"title":"V","description":"<img src='https://x/1.jpg'>"}],"articles":[{"title":"T","link":"https://x","pubDate":"2026-12-26T09:40:00.000Z","display":{}}]}"#;
        let server = Server::new(vec![("/index.json".into(), json.into()), ("/api/latest".into(), news.to_vec())]);
        let news = server.api().news().unwrap();
        assert_eq!(news.articles[0].published, "2026-12-26T09:40:00.000Z");
        assert_eq!(news.videos[0].cover().as_deref(), Some("https://x/1.jpg"));
        let systems = server.api().server_status().unwrap();
        assert_eq!(systems, [ServerStatus { name: "Platform".into(), status: "operational".into() }]);
    }

    #[test]
    fn extensions_and_input_methods_can_be_switched_off() {
        let extensions = |enable| {
            format!(
                r#"{{"enable":{enable},"languages":{{"chinese_(simplified)":[{{"file":"a.ini","version":"1"}},{{"file":"b.ini","version":"1","name":"B"}}]}}}}"#
            )
        };
        let method = r#"{"enable":true,"languages":{"chinese_(simplified)":{"file":"zh.txt","version":"0.0.1"}}}"#;
        let on = Server::repo(&[
            ("localizations/extension/index.json", &extensions(true)),
            ("input_method/index.json", method),
        ]);
        let found = on.api().extensions(Language::Simplified).unwrap();
        assert_eq!(found.iter().map(ExtensionInfo::name).collect::<Vec<_>>(), ["a", "B"]);
        assert!(on.api().extensions(Language::Traditional).unwrap().is_empty());
        assert_eq!(on.api().input_method(Language::Simplified).unwrap().unwrap().version, "0.0.1");
        assert_eq!(on.api().input_method(Language::Traditional).unwrap(), None);
        let off = Server::repo(&[("localizations/extension/index.json", &extensions(false))]);
        assert!(off.api().extensions(Language::Simplified).unwrap().is_empty());
    }

    #[test]
    fn a_version_is_loaded_once() {
        let server =
            Server::repo(&[("localizations/extension/a.ini", "k=v\n"), ("localizations/extension/b.ini", " ")]);
        let cache = tempfile::tempdir().unwrap();
        let info = |file: &str, version: &str| ExtensionInfo { file: file.into(), version: version.into(), name: None };
        let api = server.api();
        for (version, requests) in [("1", 1), ("1", 1), ("2", 2)] {
            let extension = api.extension(&info("a.ini", version), cache.path()).unwrap();
            assert_eq!((extension.text.as_str(), extension.version.as_str()), ("k=v\n", version));
            assert_eq!(server.count(), requests);
        }
        assert!(api.extension(&info("b.ini", "1"), cache.path()).is_err());
        assert!(api.extension(&info("gone.ini", "1"), cache.path()).is_err());
        let before = server.count();
        assert!(api.extension(&info("../../a.ini", "1"), cache.path()).is_err());
        assert!(api.extension(&info("a.ini", "/1"), cache.path()).is_err());
        assert_eq!(server.count(), before);
    }

    #[test]
    fn translations_are_checked_and_kept() {
        let cache = tempfile::tempdir().unwrap();
        let source = cache.path().join("source");
        write_archive(&source, &[("localizationdata/global.ini", "a=一\n".as_bytes())]);
        let page = |name: &str, body: Vec<u8>| (format!("/SCToolBox/LocalizationData/archive/{name}.tar.gz"), body);
        let server =
            Server::new(vec![page("5.0(PU)_CN_V1", std::fs::read(&source).unwrap()), page("bad", b"<html>".to_vec())]);
        let (api, folder) = (server.api(), cache.path().join("cache"));
        let mut seen = Vec::new();
        let text = api.translation("5.0(PU)_CN_V1", &folder, |done, total| seen.push((done, total))).unwrap();
        assert_eq!(text, "a=一\n");
        let size = source.metadata().unwrap().len();
        assert_eq!(seen.last(), Some(&(size, Some(size))));
        assert_eq!(api.translation("5.0(PU)_CN_V1", &folder, |_, _| panic!("loaded again")).unwrap(), text);

        // A damaged copy is replaced, a damaged download not kept.
        std::fs::write(folder.join("5.0(PU)_CN_V1.sclang"), "half").unwrap();
        assert_eq!(api.translation("5.0(PU)_CN_V1", &folder, |_, _| ()).unwrap(), text);
        assert!(api.translation("bad", &folder, |_, _| ()).is_err());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    }

    #[test]
    fn words_for_web_pages_are_loaded_once_a_version() {
        let cache = tempfile::tempdir().unwrap();
        let folder = "/SCToolBox/ScWeb_Chinese_Translate/raw/branch/main/json/locales";
        let server = |version: &str, rsi: &str| {
            let mut pages = vec![(format!("{folder}/versions.json"), format!(r#"{{"rsi":"{version}"}}"#).into_bytes())];
            for list in &web::LISTS {
                let text = if list.version == "rsi" { rsi } else { "{}" };
                pages.push((format!("{folder}/{}", list.file), text.as_bytes().to_vec()));
            }
            Server::new(pages)
        };
        let home = |server: &Server| {
            let rules = server.api().web_words(cache.path())?;
            let word = sctoolbox_web::words(&rules, "https://robertsspaceindustries.com/").remove("home");
            anyhow::Ok(word.map(|word| word.to_string()))
        };
        let first = server("1", r#"{"Home":"首页"}"#);
        assert_eq!(home(&first).unwrap().as_deref(), Some("首页"));
        assert_eq!(first.count(), 1 + web::LISTS.len());
        assert_eq!(home(&first).unwrap().as_deref(), Some("首页"));
        assert_eq!(first.count(), 2 + web::LISTS.len());
        let next = server("2", r#"{"Home":"主页"}"#);
        assert_eq!(home(&next).unwrap().as_deref(), Some("主页"));
        assert_eq!(next.count(), 2);
        assert!(home(&server("../3", "{}")).is_err());
        assert!(home(&server("4", "<html>")).is_err());
        assert!(home(&Server::new(Vec::new())).is_err());
    }

    #[test]
    fn a_launchers_script_is_loaded_once() {
        let cache = tempfile::tempdir().unwrap();
        let source = cache.path().join("source");
        let script = "const SC_TOOLBOX_ENABLED_LOCALIZATION = \"en\";\n\n页面\n";
        let page = |version: &str, name: &str, content: &str| {
            write_archive(&source, &[("rsilauncherenhance/README.md", b"no"), (name, content.as_bytes())]);
            (format!("/SCToolBox/RSILauncherEnhance/archive/{version}.tar.gz"), std::fs::read(&source).unwrap())
        };
        let server = Server::new(vec![
            page("b2243dcc", "rsilauncherenhance/main.js", script),
            page("0bad", "rsilauncherenhance/main.js", "<html>"),
            page("0bad2", "rsilauncherenhance/other.js", script),
        ]);
        let (api, folder) = (server.api(), cache.path().join("launcher"));
        for _ in 0..2 {
            assert_eq!(api.launcher_script("b2243dcc", &folder).unwrap().as_deref(), Some(script));
            assert_eq!(server.count(), 1);
        }
        std::fs::write(folder.join("b2243dcc.tar.gz"), "half").unwrap();
        assert_eq!(api.launcher_script("b2243dcc", &folder).unwrap().as_deref(), Some(script));
        assert_eq!(api.launcher_script("404", &folder).unwrap(), None);
        for damaged in ["0bad", "0bad2", "../b2243dcc"] {
            assert!(api.launcher_script(damaged, &folder).is_err(), "{damaged}");
        }
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        // No answer at all is not "none for this version".
        let hosts = Hosts { git: "http://127.0.0.1:1".into(), ..api.hosts.clone() };
        assert!(Api::new(hosts, false).launcher_script("404", &folder).is_err());
    }

    #[test]
    fn the_host_comes_from_dns_if_it_answers() {
        let txt = |hosts: &str| {
            let json = format!(r#"{{"Status":0,"Answer":[{{"name":"x","type":16,"data":"\"{hosts}\""}}]}}"#);
            ("/resolve?name=git.dns.scbox.org&type=TXT".to_owned(), json.into_bytes())
        };
        let host = |server: &Server| {
            let mut api = server.api();
            api.hosts.git = "http://built-in".into();
            (api.discover_hosts(), api.hosts.git)
        };
        let good = Server::new(vec![txt("http://127.0.0.1:1,$URL/"), (GIT_HOSTS.1.into(), b"{}".to_vec())]);
        assert_eq!(host(&good), (true, good.url.clone()));
        let built_in = (false, "http://built-in".to_owned());
        assert_eq!(host(&Server::new(vec![txt("http://127.0.0.1:1")])), built_in);
        assert_eq!(host(&Server::new(vec![txt("$URL")])), built_in);
        assert_eq!(host(&Server::new(Vec::new())), built_in);
    }

    #[test]
    fn names_are_looked_up_over_https_when_asked() {
        let record = br#"{"Answer":[{"data":"other.invalid."},{"data":"127.0.0.1"}]}"#;
        let server = Server::new(vec![
            ("/resolve?name=made-up.invalid&type=A".into(), record.to_vec()),
            (format!("{REPO}/sc_doctor/countdown.json"), b"[]".to_vec()),
        ]);
        let git = server.url.replace("127.0.0.1", "made-up.invalid");
        let hosts = Hosts { git, ..server.api().hosts };
        assert!(Api::new(hosts.clone(), true).festivals().unwrap().is_empty());
        assert!(Api::new(hosts, false).festivals().is_err());
    }

    /// Against answers saved from the real servers: `SCT_ANSWERS` is their
    /// folder.
    #[test]
    #[ignore = "downloads the installer of v3"]
    fn a_real_installer() {
        let folder = tempfile::tempdir().unwrap();
        let api = Api::new(Hosts::default(), false);
        let installer = api.release("V3.4.1").unwrap().installer().unwrap();
        api.installer(&installer, &folder.path().join("V3.4.1_SETUP.exe"), |_| ()).unwrap();
        println!("{installer:?}");
    }

    #[test]
    #[ignore = "needs saved answers"]
    fn the_real_answers_parse() {
        let folder = PathBuf::from(std::env::var_os("SCT_ANSWERS").unwrap());
        let read = |name: &str| std::fs::read(folder.join(name)).unwrap();
        let repo = |path: &str, name: &str| (format!("{REPO}/{path}"), read(name));
        let server = Server::new(vec![
            repo("sc_doctor/version.json", "version.json"),
            repo("sc_doctor/placard.json", "placard.json"),
            repo("sc_doctor/countdown.json", "countdown.json"),
            repo("sc_doctor/torrent.json", "torrent.json"),
            repo("sc_doctor/tracker.list", "tracker.list"),
            repo("localizations/chinese_(simplified).json", "zh.json"),
            repo("localizations/chinese_(traditional).json", "tw.json"),
            repo("localizations/extension/index.json", "ext.json"),
            repo("input_method/index.json", "im.json"),
            ("/index.json".into(), read("status.json")),
            ("/api/latest".into(), read("latest.json")),
            (format!("/resolve?name={}&type=TXT", GIT_HOSTS.0), read("git.txt.json")),
        ]);
        let api = server.api();
        println!("{:?}\n{:?}", api.app_version().unwrap(), api.placard().unwrap());
        println!("{:?}\n{:?}", api.festivals().unwrap(), api.torrents().unwrap());
        println!("{} trackers, {:?}", api.trackers().unwrap().len(), api.server_status().unwrap());
        println!("{} articles", api.news().unwrap().articles.len());
        for language in Language::ALL {
            let all = api.translations(language).unwrap();
            println!("{} translations", all.len());
            println!("{:?} {:?}", api.extensions(language).unwrap(), api.input_method(language).unwrap());
        }
        println!("{:?}", lookup(&api.agent, &api.hosts.dns, GIT_HOSTS.0, "TXT").unwrap());
    }

    #[test]
    fn paths_are_encoded() {
        assert_eq!(encode("a/chinese_(simplified).json"), "a/chinese_(simplified).json");
        assert_eq!(encode("汉 ?#"), "%E6%B1%89%20%3F%23");
    }
}
