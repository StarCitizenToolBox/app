//! One download: probe, parallel connections driven by the planner, positional writes, progress.
//!
//! The first connection is also the probe: a plain `GET` (no Range, as IDM does — D-007) that
//! keeps streaming from byte 0 while further connections split the file (notes/ENGINE.md §1).
//! Range support is learned from the first range answer: 206 confirms it; 200 means the server
//! ignores ranges, so the file goes back to the probe connection alone.
//! One HTTP/1.1 client per download, shared by its connections: one pool (keep-alive sockets
//! reused between segments, TLS sessions resumed) with at most `connections()` requests at a
//! time, since each worker has one request in flight.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Response, StatusCode};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::disk;
use crate::dns;
use crate::headertext::header_value;
use crate::html;
use crate::limiter::Limiter;
use crate::naming;
use crate::net;
use crate::planner::{Claim, Planner, WorkerId};
use crate::ruleheaders::{RuleHeaders, dress};
use crate::sites::{self, PageSays, Refusal};
use crate::sparse;
use crate::state::{ResumeState, Validators, state_path};

/// Bytes buffered per connection before claiming and writing them. Each batch is one buffer of
/// exactly this capacity, filled and never grown (`Writer::push`): what a connection holds in
/// memory is what it counts (`Writer::in_memory`).
const BATCH: usize = 256 * 1024;
/// Written batches a connection keeps for the next ones rather than freeing them and asking
/// the allocator again (`Writer::spare`): one write's worth.
const SPARE_MAX: usize = WRITE_MAX / BATCH;
/// Received bytes are written at least this often, so a slow connection shows progress and a
/// pause keeps what arrived.
const FLUSH_EVERY: Duration = Duration::from_secs(1);
/// While the disk takes a connection's write, what it receives meanwhile waits in memory, up to
/// the connection's share of the download's budget (`hold_budget`), and only then does it stand
/// still for the disk (`Writer`). While the resume state's flush runs the budget is at most
/// this: a flush on NTFS holds every write to the file (measured: 3-10 s on a slow disk, #361),
/// and the connections keep receiving through it. About 2 s of a 1 Gbit/s link: room for the
/// first flush, which can only be guessed (`Synced::fits` starts the others only when the
/// memory covers them). Never more than `FREE_SHARE` of the memory the computer has free.
const HOLD_MAX: u64 = 256 << 20;
/// The budget while no flush runs (#2449): each connection's write under way and the next one
/// filling, so the network and the disk both keep going. A disk behind for any other reason
/// (slower than the network, or busy) holds the writes to its own pace whatever waits in
/// memory: with `HOLD_MAX` all the time, the memory filled up and stayed full for nothing. A
/// 1 GiB download from a fast local server (the disk the slower side) held 300 MB more than
/// 0.5.2 did, and took as long (1.9 s).
const HOLD_STEADY: u64 = 32 << 20;
/// A download holds at most this share of the memory the system says is free (`crate::ram`):
/// 1/8, so `HOLD_MAX` once 2 GiB are free.
const FREE_SHARE: u64 = 8;
/// The most one write of a connection carries (`Writer::send`): what waited in memory goes to
/// a disk that sets the pace in steps this small, so the waits stay short and even.
const WRITE_MAX: usize = 4 << 20;
/// A connection that stood still this long for the disk tells the others the disk sets the
/// pace (`too_slow`).
const DISK_HELD: Duration = Duration::from_millis(50);
/// A response's speed says what one connection to this server can do once it has run this long
/// (and brought 256 KiB, `yardstick`): long enough that what was already on its way when it
/// began doesn't count for much.
const BEST_AFTER: Duration = Duration::from_millis(100);
/// What the connections of a download bring together is measured over windows this long
/// (`note_link`): the best one says what the link to this server carries, and the share of it
/// each receiving connection gets is what one connection can do while they share it (#896).
const LINK_WINDOW: Duration = Duration::from_secs(1);

/// Shedding a slow connection (`Options::shed_slow`): after `SHED_GRACE` on a response, a
/// connection under 1/`SHED_RATIO` of what one connection can do (`shed_bar`), with more than
/// `SHED_LEFT` of work left at its own pace, reconnects. A slow TCP path (or a slow server
/// slot) rarely survives a new request, and otherwise every free connection can end up stuck
/// on one (measured: 14 s instead of ~2 s for 32 MiB when every third request was slow).
const SHED_GRACE: Duration = Duration::from_secs(2);
const SHED_RATIO: u64 = 4;
const SHED_LEFT: Duration = Duration::from_secs(2);
/// A download starts with one connection per this many bytes (at most `max_connections`).
const INITIAL_PIECE: u64 = 64 * 1024;
/// A connection silent this long while the others receive is stalled (`Planner::stalled`;
/// longer when its own pauses are; a wait for the disk isn't silence, `Planner::disk_wait`): it
/// reconnects, and a free connection takes over its last
/// piece. A stalled connection held the end of the download until it woke up or its read timed
/// out (30 s): data had to arrive for it to be found slow.
const STALL_AFTER: Duration = Duration::from_secs(2);
/// How often a receiving connection looks up from its socket: to write the bytes it holds while
/// nothing arrives, and to notice that it has stalled.
const LOOK_UP_EVERY: Duration = Duration::from_millis(250);
/// How long a free connection with nothing to take waits before it looks again: while others
/// still run, one of them may stall or fail and leave work behind.
const IDLE_LOOK: Duration = Duration::from_millis(200);
/// A pending connection is taken over after this many first-byte times of the probe (and never
/// sooner than PREEMPT_MIN).
const PREEMPT_TTFB: u32 = 2;
const PREEMPT_MIN: Duration = Duration::from_millis(20);
/// The most connections a download offers to use (IDM's ceiling too).
pub const MAX_CONNECTIONS: u32 = 32;
/// The most connections once the user allows more than `MAX_CONNECTIONS` (issue #12); the
/// engine never opens more, whatever it is given.
pub const MAX_CONNECTIONS_UNLOCKED: u32 = 128;

#[derive(Clone, Debug)]
pub struct Options {
    /// Other addresses of the same file (#1693): parts come from them beside the download's own
    /// address once each proved to be the same file (`crate::mirrors`). Empty: none, and the
    /// download goes as it always did.
    pub mirrors: Vec<Url>,
    /// Max simultaneous connections. IDM's default is 8 (notes/ENGINE.md §4). Read through
    /// [`Options::connections`], which keeps it in `1..=MAX_CONNECTIONS_UNLOCKED`.
    pub max_connections: u32,
    /// Smallest half a split may leave. IDM split pieces down to ≤ 12.6 KB (lab S4, D-007).
    pub min_split: u64,
    pub connect_timeout: Duration,
    /// Max silence on a connection before it is considered dead.
    pub read_timeout: Duration,
    /// Consecutive failures after which a connection gives up (it retires if others are
    /// still working, otherwise the download fails).
    pub max_retries: u32,
    /// The first retry is immediate (as IDM, lab S5); then this delay, doubling, capped at 30 s.
    /// A busy server's waits (`Busy`) are counted in it too.
    pub retry_delay: Duration,
    /// How long a server may stay busy (429, 503) while none of our connections is open to it
    /// before the download stops (`Busy`); while some are, it never does.
    pub busy_give_up: Duration,
    /// The download's User-Agent: by default the automatic one (`agent::automatic`, the default
    /// browser's), else the user's or the one a browser handed over.
    pub user_agent: String,
    /// `user_agent` is MDM's automatic one, not one the user set or a browser handed over: a
    /// site that wants an agent of its own (Google Drive's hosts, `sites::user_agent`) gets it.
    /// [`Options::speak_as`] sets another agent and clears this.
    pub automatic_agent: bool,
    /// Asked with instead of `user_agent` when the server refuses the first request with 403
    /// (#372): a browser's User-Agent on a connection that isn't a browser's trips some sites'
    /// bot checks (Cloudflare, seen on a public PDF), while MDM's own passes. Set when
    /// `user_agent` is the browser's. A later 403 is left to the download.
    pub agent_fallback: Option<String>,
    /// The download's last try at a site whose bot check refused it (`refused_as_a_program`)
    /// and the browser-like connection too (#668): its first request once more, on MDM's own
    /// connection, with this User-Agent instead (#1422). MDM's own name
    /// (`agent::OWN_USER_AGENT`): SourceForge's check lets programs that say what they are
    /// through, and refuses whatever claims to be a browser without connecting like one. The
    /// site is then remembered for the session (`agent::own_for`): its next downloads ask this
    /// way at once. Asked with too when the server closes the connection on the download's
    /// User-Agent twice without any answer (Hetzner's speed test files, #3470). None: no such
    /// try (the download's User-Agent is one the user chose, or a stream's that must stay its
    /// resolver's); a User-Agent in the request's own headers is the caller's choice too, never
    /// replaced.
    pub own_agent: Option<String>,
    /// From the browser: the address its own download of this file ended at, its redirects
    /// followed. When the address asked for is refused before any byte (`link_refused`: a
    /// one-time link the browser already spent, whatever status it then answers, #2358; a token
    /// bound to its session, a site that turns away whatever isn't that browser, or answers
    /// with its page, #701; a bot check in front of the link only, #2614), the download and its
    /// look (`probe_kept`) ask there once instead
    /// (#630), the address's cookies and logins going only if it is the same site
    /// (`scoped_headers`).
    /// A form's fallback is a GET; its POST body goes only to the original address.
    /// Never through a service account.
    pub browser_final: Option<Url>,
    /// How often resume state is saved (IDM: "several times per minute").
    pub save_interval: Duration,
    /// Speed limit for this download, bytes/s (IDM's limiter is per file). None = unlimited.
    pub speed_limit: Option<u64>,
    /// Before continuing a segment that already has data on disk, re-fetch up to this many of
    /// its last written bytes and compare them (IDM's resume overlap check; catches changed
    /// files on servers without validators). 0 turns it off.
    pub verify_overlap: u64,
    /// Fixed addresses for host names, like hosts-file entries (tests).
    pub hosts: Vec<(String, Vec<std::net::IpAddr>)>,
    /// Hosts this download asks over one IP family only (IPv4 when true): they refused it with
    /// 403 over the other one (#1660, a link signed for one family's address). The download's
    /// own: every client it makes follows it, and no other download does. Set by the engine.
    pub family: Vec<(String, bool)>,
    /// Options → Connection → DNS: who answers the names (#36).
    pub dns: crate::dns::DnsChoice,
    /// Options → Proxy / Socks → Network adapter (#35): the adapter every connection goes
    /// through, or none at all.
    pub route: crate::net::Route,
    /// A service account that unlocks this download's link first (#44, `crate::unlock`): asked
    /// before the first request and when the direct link dies. Not in the resume state (like
    /// the headers): whoever resumes gives it again.
    pub unlocker: Option<Arc<dyn crate::unlock::Unlocker>>,
    /// Options → Proxy / Socks.
    pub proxy: Proxy,
    /// A limit shared by every download using the same limiter (a global speed cap), on top
    /// of the download's own.
    pub global: Option<Arc<Limiter>>,
    /// The finished file must have this hash (the user's or a published one: `Hash::origin`);
    /// without one, it is checked against the hash its server announces, if any, which only
    /// warns (#2064).
    pub checksum: Option<crate::verify::Hash>,
    /// Reconnect a connection far slower than the others (see `SHED_*`). Beyond IDM's rule.
    pub shed_slow: bool,
    /// Connection caps learned per host, shared by the downloads that use the same table.
    pub host_limits: Option<Arc<crate::hosts::HostLimits>>,
    /// Resume across a changed modification time (IDM: "Ignore file modification time changes
    /// when resuming a download"): servers that stamp every answer with a new date would
    /// otherwise make each resume start over. Only an ETag then tells a changed file.
    pub ignore_mtime: bool,
    /// An explicit repair chosen for this resume (none: strict; a mismatch stops). Safe
    /// re-downloads every saved byte; unsafe keeps the bytes that looked good at the places it
    /// compared, and needs the file's checksum, which the finished file must match.
    pub repair: Option<RepairMode>,
    /// Where a resume stopped by a mismatch leaves its report (`crate::report`): MDM's own
    /// folder, never the one the file is saved in. None: no report.
    pub report_dir: Option<PathBuf>,
    /// Give the finished file the server's date (IDM: "Set file creation date as provided by
    /// the server"): created and modified times from `Last-Modified`.
    pub server_time: bool,
    /// The user chose to replace the file already at the destination (#1088: a system Save
    /// dialog's "Replace?" answered Yes): a file there doesn't count as taken, and it is replaced
    /// only as the download completes, so a download that fails or is cancelled leaves it as it
    /// was. One that can't be replaced then (open in another program, read-only) is kept, and
    /// the download takes the next free numbered name. Off: a file there is never replaced.
    /// [`Destination::Dir`] ignores it (the server names that file).
    pub replace_existing: bool,
    /// FTP data connections: passive (the client connects; IDM's "Use passive mode for FTP",
    /// on by default), else active (the server connects back).
    pub ftp_passive: bool,
    /// Certificates (DER) trusted besides the system's for FTPS and HTTPS (tests' own CA).
    pub extra_roots: Vec<Vec<u8>>,
    /// Send every request as POST with this body, the Content-Type coming from the headers (a
    /// browser form's download). Redirects go as in browsers: 301, 302 and 303 turn it into a
    /// GET without the body (and without its Content-Type), 307 and 308 keep both. A POST may
    /// have side effects, so further connections repeat it only once an answer has shown that
    /// the server takes ranges (206 or `Accept-Ranges: bytes`); until then the first
    /// connection takes the whole file alone. Not stored in the resume state (like the
    /// headers): whoever resumes gives it again. HTTP only.
    pub post: Option<Bytes>,
    /// Called with the part file's path right after the engine creates it, before any data
    /// is written: once per new download (`Download::start`, `fetch`), never by a resume, which
    /// writes into the part file it finds. The part file is renamed (never copied) to the final
    /// name, so whatever the hook attaches to it — Windows' Mark of the Web stream, macOS'
    /// quarantine attribute — stays with the finished file.
    pub on_file_created: Option<FileHook>,
    /// From the browser: the MIME type its own download had. A web page where it had another
    /// type is the server refusing MDM (a firewall's "The requested URL was rejected"), an error
    /// and never saved as the file (#533, `expects_other_file`).
    pub expected_type: Option<String>,
    /// From the browser: the size its own download announced. A file larger than any waiting
    /// page: a web page in its place is the site's (a countdown, a captcha), never the file
    /// (#701, `expects_other_file`).
    pub expected_size: Option<u64>,
    /// From the browser: the title of the page a media file was played on (#800). A download
    /// the engine names ([`Destination::Dir`]) whose address names nothing (a script, a bare id,
    /// `videoplayback`) is named by it ([`naming::answer_name`]).
    pub page_title: Option<String>,
    /// From the browser (#607): the web page the download was started from, whole (its tab's
    /// address), where the Referer is often the site's address alone. A site whose file
    /// addresses expire and are given on that page (Rapidgator's file page, `sites::origin`) is
    /// asked there again for a fresh one when the address stops working. Not in the resume state
    /// (like the headers): whoever resumes gives it again.
    pub page: Option<Url>,
    /// The page the Referer named before it was cut for where the browser's download ended
    /// ([`headers_at_end`]): for the download's own use (`pages_of`), sent to nobody. Set by the
    /// engine.
    pub referer_page: Option<Url>,
    /// The most one request asks for (bytes): every request, the first one too, is a range of
    /// at most this many, the next one following on the same connection. For servers that slow
    /// a long answer down (YouTube's media servers serve 10 MB ranges at full speed and a whole
    /// file at a fraction of it: yt-dlp's `http_chunk_size`, #769). None: each connection asks
    /// for its whole part at once. HTTP only, never with a POST.
    pub request_cap: Option<u64>,
    /// Tests and measurements: a disk slower than the network, behind a write cache, whose
    /// flush holds every write to the file (as NTFS's does, #361, #782). None: the real disk.
    #[doc(hidden)]
    pub slow_disk: Option<crate::slowdisk::SlowDisk>,
    /// Hand the finished download's last resume state back ([`Snapshot::kept`]) instead of only
    /// removing its file: an archive test that finds damage downloads those parts again from it,
    /// under the same validators (#1661, [`crate::repair`]). The state file still goes.
    pub keep_state: bool,
    /// A site rule says so (#1778): the first request goes the way a browser connects (#668,
    /// `crate::browserlike`) at once, not only once the site has refused MDM's own connection.
    /// When that fails (a build without it, a site that refuses it too), MDM's own connection is
    /// asked as usual. Never for a form's POST or through a service account.
    pub browser_first: bool,
    /// The headers the site rules add (#1778, [`crate::ruleheaders`]): every request of the
    /// download, a redirect's too, carries those for its own address. Not in the resume state
    /// (like the headers): whoever resumes gives them again.
    pub rule_headers: Option<RuleHeaders>,
    /// Certificates the user chose to trust for their `(host, port, sha256)` (#1964).
    pub allowed_certs: Vec<crate::tls::AllowedCert>,
    /// The download's cookies (#1540, `crate::cookies`): the browser's for each host it
    /// belongs to (the address's, its redirects', where they ended), and the ones servers set on
    /// the way. Shared by everything one download asks, its look included; none: a jar of its
    /// own is made as it starts. Never two downloads' (each start makes or is given its own).
    pub cookie_jar: Option<Arc<crate::cookies::CookieJar>>,
}

/// A callback given the path of a file the engine created (`Options::on_file_created`).
#[derive(Clone)]
pub struct FileHook(pub Arc<dyn Fn(&Path) + Send + Sync>);

impl FileHook {
    pub fn new(f: impl Fn(&Path) + Send + Sync + 'static) -> Self {
        FileHook(Arc::new(f))
    }
}

impl std::fmt::Debug for FileHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileHook")
    }
}

/// Which proxy downloads go through (Options → Proxy / Socks).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Proxy {
    /// "No proxy/socks" (IDM's default): direct connections. yt-dlp and gallery-dl are given no
    /// proxy setting, so they keep the system's and the environment's (#1616).
    #[default]
    None,
    /// "No proxy/socks" chosen on purpose (#1616): direct connections as [`Proxy::None`], and
    /// yt-dlp and gallery-dl are kept off the system's and the environment's proxy too.
    Direct,
    /// "Use system settings": Windows' proxy (and the environment's).
    System,
    /// "Manual proxy/socks configuration": `http://host:port` (or `socks5://…`), with an
    /// optional login, for the listed schemes.
    Manual {
        url: String,
        login: Option<(String, String)>,
        http: bool,
        https: bool,
    },
    /// "Use automatic configuration script": the script decides per address (`pac`); one
    /// that doesn't run leaves it to the system's settings.
    Pac { script: Arc<str> },
}

/// Whether the engine can download `url`: http, https, ftp, ftps (implicit TLS) and ftpes
/// (explicit TLS). Magnet links are the torrent engine's.
pub fn supported(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") || crate::ftp::is_ftp(url)
}

impl Default for Options {
    fn default() -> Self {
        Options {
            mirrors: Vec::new(),
            max_connections: 8,
            min_split: 12 * 1024,
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(30),
            max_retries: 5,
            retry_delay: Duration::from_secs(1),
            busy_give_up: BUSY_GIVE_UP,
            user_agent: crate::agent::automatic(),
            automatic_agent: true,
            agent_fallback: None,
            own_agent: None,
            browser_final: None,
            save_interval: Duration::from_secs(2),
            speed_limit: None,
            verify_overlap: 64,
            hosts: Vec::new(),
            family: Vec::new(),
            dns: Default::default(),
            route: Default::default(),
            unlocker: None,
            proxy: Proxy::None,
            global: None,
            checksum: None,
            shed_slow: true,
            host_limits: None,
            ignore_mtime: false,
            repair: None,
            report_dir: None,
            server_time: false,
            replace_existing: false,
            ftp_passive: true,
            extra_roots: Vec::new(),
            post: None,
            on_file_created: None,
            expected_type: None,
            expected_size: None,
            page_title: None,
            referer_page: None,
            page: None,
            request_cap: None,
            slow_disk: None,
            keep_state: false,
            browser_first: false,
            rule_headers: None,
            allowed_certs: Vec::new(),
            cookie_jar: None,
        }
    }
}

impl Options {
    /// Speak as `agent` (the user's, a browser's) instead of the automatic User-Agent.
    pub fn speak_as(&mut self, agent: String) {
        self.user_agent = agent;
        self.automatic_agent = false;
    }

    /// A site's own User-Agent may replace this download's (`request_agent`): the agent is the
    /// automatic one, or MDM's former one (#372's fallback, D-007), as before #668.
    pub(crate) fn site_agent(&self) -> bool {
        self.automatic_agent || self.user_agent == crate::agent::IE11_USER_AGENT
    }

    /// The connections this download may open: `max_connections` in
    /// `1..=MAX_CONNECTIONS_UNLOCKED` (a hand-edited setting can hold anything).
    pub fn connections(&self) -> u32 {
        self.max_connections.clamp(1, MAX_CONNECTIONS_UNLOCKED)
    }

    /// These options with a cookie jar: the one they have, else a new one (`cookie_jar`).
    fn with_jar(&self) -> Options {
        let mut o = self.clone();
        if o.cookie_jar.is_none() {
            o.cookie_jar = Some(Arc::new(crate::cookies::CookieJar::new()));
        }
        o
    }

    /// The same options without their cookie jar: for clients whose callers decide each
    /// request's cookies themselves (`http_client`, `hop_client`).
    fn without_jar(&self) -> Options {
        Options {
            cookie_jar: None,
            ..self.clone()
        }
    }

    /// These options for one job, and its site rules, which remember that job's refusals only
    /// ([`RuleHeaders::for_a_job`]).
    fn for_a_job(mut self) -> (Options, Option<RuleHeaders>) {
        self.rule_headers = self.rule_headers.map(|r| r.for_a_job());
        let rules = self.rule_headers.clone();
        (self, rules)
    }

    /// Whether a request of this download went over HTTPS, or what named its address did.
    fn came_over_https(&self) -> bool {
        self.rule_headers.as_ref().is_some_and(RuleHeaders::secure)
            || self.cookie_jar.as_ref().is_some_and(|j| j.went_secure())
    }

    /// These options for a download whose way here was HTTPS (`secure`).
    pub(crate) fn after_https(mut self, secure: bool) -> Options {
        self.rule_headers = self.rule_headers.map(|r| r.after_https(secure));
        self
    }

    /// `own` headers as a request to `url` carries them, the site rules' for it among them: to
    /// look at. The requests put them on themselves ([`Ask`]).
    pub(crate) fn headers_at(&self, url: &Url, own: &HeaderMap) -> HeaderMap {
        dress(self.rule_headers.as_ref(), url, own, None, false).0
    }

    /// `request_cap`, when it applies: some bytes, without a form's POST.
    fn cap(&self) -> Option<u64> {
        self.request_cap.filter(|c| *c > 0 && self.post.is_none())
    }
}

#[derive(Clone, Debug)]
pub enum Destination {
    /// Save into this folder under the name the server/URL suggests (numbered if taken).
    Dir(PathBuf),
    /// Save exactly here.
    File(PathBuf),
    /// Save here, or under the next free numbered name in its folder (`naming::unique_path`)
    /// when this one is taken as the download starts: a name given before its folder was looked
    /// at (#743: a window that waits for a sleeping drive freezes), decided here, beside it.
    Free(PathBuf),
}

impl Destination {
    /// The folder the download is saved in.
    pub fn folder(&self) -> &Path {
        match self {
            Destination::Dir(dir) => dir,
            Destination::File(p) | Destination::Free(p) => p.parent().unwrap_or(Path::new("")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub url: Url,
    /// Extra headers sent on every request (Referer, Cookie, Authorization …).
    pub headers: HeaderMap,
    pub dest: Destination,
}

/// Cloneable (the network and disk errors it wraps are shared), so a snapshot can carry the
/// failure itself for an interface to word in its own language (`Snapshot::failure`).
#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", describe_http(.0))]
    Http(Arc<reqwest::Error>),
    #[error("server answered {0}")]
    Status(StatusCode),
    /// 401 or 403 to a request that went without a site rule's sign-in, its address being plain
    /// HTTP (`ruleheaders::for_connection`): the rule has a box for it.
    #[error(
        "the server answered {0}: a secure page or link led to this unprotected (http) address, which gets the site rule's Cookie and Authorization only when the rule's box \"Send Cookie and Authorization on to unprotected (http) addresses\" is ticked"
    )]
    RuleKeptBack(StatusCode),
    /// The site's bot check refused the request: it lets browsers through, not programs (#376).
    /// Cloudflare says so in its answer (`cf-mitigated: challenge`).
    #[error("the site's bot check refused the download")]
    BotCheck,
    /// 429 / 503: the server is busy; retry after its `Retry-After` when it gives one.
    #[error("server busy ({0})")]
    Throttled(StatusCode, Option<Duration>),
    #[error("server sent an unexpected range: {0}")]
    BadRange(String),
    #[error("connection closed before the segment was complete")]
    ShortBody,
    #[error("the file changed on the server")]
    FileChanged,
    /// The server ignores ranges and the probe connection can't take the file back alone.
    #[error("the server does not support ranges")]
    NoRanges,
    #[error("cannot resume: {0}")]
    BadState(String),
    #[error("disk: {0}")]
    Io(Arc<io::Error>),
    /// Checked before starting: the file and a safety margin don't fit on the drive.
    #[error("not enough disk space: {} needed, {} free", disk::human(*needed), disk::human(*free))]
    NoSpace { needed: u64, free: u64 },
    /// The drive filled up while downloading (another program took the space).
    #[error("the disk is full")]
    DiskFull,
    #[error("{} is too big for this {file_system} drive (files up to 4 GB)", disk::human(*size))]
    TooBigForDrive { size: u64, file_system: String },
    #[error("cancelled")]
    Cancelled,
    /// The chosen network adapter is down, or can't reach this server (#35).
    #[error(transparent)]
    Adapter(#[from] crate::net::NetError),
    /// Another download in this process is writing to the same file.
    #[error("already being downloaded: {0}")]
    InUse(PathBuf),
    /// The save folder can't be reached or created (a removed drive, an offline share).
    #[error("the folder {} is not available (drive removed or network share offline?)", .0.display())]
    DestinationUnavailable(PathBuf),
    /// The drive or network share went away while downloading.
    #[error("the drive or network share is no longer available")]
    DriveGone,
    /// Longer than Windows programs can open (MAX_PATH).
    #[error("the path is too long for Windows: {}", .0.display())]
    PathTooLong(PathBuf),
    /// A web page came instead of the file (a file host's countdown or captcha, a sign-in wall,
    /// an expired link's notice, #533, #701): the browser gets past it, MDM doesn't.
    #[error(
        "the site sent a web page instead of the file (a waiting page, a captcha or a sign-in): open the link in your browser, finish there, and the download comes back to MDM"
    )]
    GotWebPage,
    /// The server's answer is no larger than a web page (`sent` bytes) where the browser's own
    /// download of the link was a file of `size` bytes, larger than any page (#1460), or a short
    /// text refusal in place of a binary format (#3829): never saved as the file.
    #[error("{}", not_the_file_message(.size, .sent))]
    NotTheFile { size: Option<u64>, sent: u64 },
    /// A full answer to a range request for the same, unchanged file: the server (or one CDN
    /// edge) didn't serve the range this time. Retried; the file did not change.
    #[error("the server did not send the requested part")]
    RangesUnavailable,
    /// The redirected address stopped working and the original address no longer leads to this
    /// file: the user has to give a fresh address (Refresh download address).
    #[error("the download link has expired (refresh the download address)")]
    LinkExpired,
    /// This connection was far slower than the others: it reconnects for the rest of its
    /// segment (not a failure).
    #[error("much slower than the other connections; reconnecting")]
    SlowConnection,
    /// The finished file doesn't have the expected hash; it stays as the part file.
    #[error("the file's {0} checksum doesn't match (the data is kept; redownload it)")]
    ChecksumMismatch(&'static str),
    /// The server sent the file compressed for the way (`Content-Encoding`, #2643) and what
    /// arrived doesn't uncompress: damaged or cut short. It stays as the part file.
    #[error(
        "the server sent the file compressed ({coding}) and it doesn't uncompress: {detail} (redownload it)"
    )]
    Undecodable {
        coding: &'static str,
        detail: String,
    },
    /// An FTP server's refusal: its reply code and text.
    #[error("the FTP server answered {code} {text}")]
    FtpReply { code: u32, text: String },
    /// A network failure outside HTTP (FTP's sessions): `cause` as the system words it.
    #[error("{}", describe_net(*.kind, .cause))]
    Net { kind: NetKind, cause: String },
    /// A site's own refusal (Google Drive's quota page, its sign-in wall, a folder link, #34):
    /// retrying now won't help, the user has to do something else.
    #[error("{0}")]
    Refused(Refusal),
    /// A secure connection (HTTPS, FTPS) on a system without trusted certificates to check
    /// the server with (a minimal Linux without `ca-certificates`, #264).
    /// Files can't be taken out of a ZIP on its server (#1775, `remotezip`): why.
    #[error("{0}")]
    Zip(crate::remotezip::Problem),
    #[error("{}", crate::tls::NO_ROOTS)]
    NoCertificates,
    /// The server's certificate was refused (expired, not trusted, for another name): what a
    /// browser warns about. Retrying won't help unless the user allows it (#762, #1964).
    #[error("{0}")]
    Certificate(crate::tls::CertRefusal),
}

/// What failed on the network (`Error::Net`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetKind {
    Connect,
    /// The server went quiet.
    Timeout,
    /// The connection broke while receiving.
    Lost,
    /// The secure connection failed (an untrusted certificate, a handshake the server refused).
    Tls,
}

impl Error {
    /// The download stopped because its address no longer gives the file: it expired, or the
    /// server answers it 401, 403, 404 or 410 (a signed link's end), or with a web page (a file
    /// host's, #701). A fresh address for the same file (Refresh download address, the browser's
    /// next download of it) is what helps; the interface waits for one.
    pub fn wants_new_address(&self) -> bool {
        matches!(self, Error::Status(s) | Error::RuleKeptBack(s) if matches!(s.as_u16(), 401 | 403 | 404 | 410))
            || matches!(
                self,
                Error::LinkExpired | Error::GotWebPage | Error::NotTheFile { .. }
            )
    }

    /// The address no longer serves this file (or refuses us): retrying won't help.
    fn link_dead(&self) -> bool {
        matches!(self, Error::Status(s) if matches!(s.as_u16(), 401 | 403 | 404 | 410 | 416))
            || matches!(
                self,
                Error::GotWebPage | Error::NotTheFile { .. } | Error::LinkExpired | Error::BotCheck
            )
            // A site's refusal; a service's, unless waiting helps (#44).
            || matches!(self, Error::Refused(r) if !matches!(r, Refusal::Service { fault, .. } if fault.retry_wait().is_some()))
            // Login refused; no such file (or no permission); a name the server won't take.
            || matches!(self, Error::FtpReply { code: 530 | 532 | 550 | 553, .. })
    }

    /// Errors that stop the whole download instead of being retried by a connection.
    fn is_fatal(&self) -> bool {
        matches!(
            self,
            Error::FileChanged
                | Error::NoRanges
                | Error::BadState(_)
                | Error::Io(_)
                | Error::NoSpace { .. }
                | Error::DiskFull
                | Error::TooBigForDrive { .. }
                | Error::DestinationUnavailable(_)
                | Error::DriveGone
                | Error::PathTooLong(_)
                | Error::Adapter(_)
                | Error::ChecksumMismatch(_)
                | Error::Undecodable { .. }
                | Error::Cancelled
                | Error::InUse(_)
                | Error::NoCertificates
                | Error::Certificate(_)
        )
    }

    /// A failure of the first request that a later try may not have: a busy server (429, 503),
    /// a server that is down for now (`server_down`), a network that failed to connect or went
    /// quiet. Never a missing file (404), a refused sign-in (401, 403), a full disk or a file
    /// that changed. The app tries a download that failed for one of these again a few times
    /// (Options → Connection, #2694), with [`download_retry_wait`] between the tries.
    pub fn transient(&self) -> bool {
        match self {
            Error::Throttled(..) => true,
            Error::Status(_) => self.server_down(),
            Error::Http(h) => h.is_connect() || h.is_timeout() || h.is_request() || h.is_body(),
            Error::ShortBody => true,
            // Too many sessions; no data connection; transfer aborted; file busy; local error.
            Error::FtpReply { code, .. } => matches!(code, 421 | 425 | 426 | 450 | 451),
            Error::Net { kind, .. } => *kind != NetKind::Tls,
            Error::Refused(Refusal::Service { fault, .. }) => fault.retry_wait().is_some(),
            _ => false,
        }
    }

    /// The server stayed silent for a whole timeout: no connection within `connect_timeout`, or
    /// no answer within `read_timeout`.
    fn silent(&self) -> bool {
        match self {
            Error::Http(h) => h.is_timeout(),
            Error::Net { kind, .. } => *kind == NetKind::Timeout,
            _ => false,
        }
    }

    /// The server, or the CDN in front of it, is down for now: a server error (500, 502, 504),
    /// Cloudflare's 520-524 and 530 (its server didn't answer). Waited out for `DOWN_PATIENCE`,
    /// not just `max_retries` quick tries. A busy server (429, 503) has its own wait (`Busy`).
    fn server_down(&self) -> bool {
        match self {
            Error::Status(s) => matches!(s.as_u16(), 500 | 502 | 504 | 520..=524 | 530),
            _ => false,
        }
    }

    /// A server turning this connection away while others work: its connection limit. FTP
    /// servers say it at login, with 421 or (vsftpd, ProFTPD) 530.
    fn refused(&self) -> bool {
        match self {
            Error::Throttled(..) => true,
            Error::Status(s) => s.as_u16() == 403,
            Error::Http(h) => h.is_connect(),
            Error::FtpReply { code, .. } => matches!(code, 421 | 530),
            Error::Net { kind, .. } => *kind == NetKind::Connect,
            _ => false,
        }
    }
}

/// How many times the first request of a download waits out a silent server (`Error::silent`,
/// a whole `connect_timeout` or `read_timeout` each) before the download fails with why: twice,
/// about a minute with the default timeouts. A server that let 30 s pass without a word rarely
/// answers on the third try, and each try more kept the window on "Connecting..." for another
/// half minute (six tries, over three minutes, #2546). Failures that come quickly (a refused
/// or reset connection) keep `max_retries`.
const FIRST_SILENCES: u32 = 2;

/// How long a server that is down (`Error::server_down`) is tried again before the download
/// fails: a site behind Cloudflare is often back within minutes.
const DOWN_PATIENCE: Duration = Duration::from_secs(600);

/// Whether try number `failures + 1` is made after `e`, the failures having started at `since`:
/// `max_retries` of them, or for `DOWN_PATIENCE` while the server is down.
fn keep_trying(
    opts: &Options,
    failures: u32,
    e: &Error,
    since: Option<std::time::Instant>,
) -> bool {
    failures <= opts.max_retries
        || e.server_down() && since.is_none_or(|t| t.elapsed() < DOWN_PATIENCE)
}

/// How long to wait before try number `failures + 1` after `e`: the first retry at once (IDM
/// reconnects within ~12 ms, lab S5), then `retry_delay` doubling up to 30 s; a busy server's
/// Retry-After wins (capped at a minute). One policy for the first request and every
/// connection; a busy server's answers have their own (`Busy`).
fn retry_wait(opts: &Options, failures: u32, e: &Error) -> Option<Duration> {
    match e {
        Error::Throttled(_, Some(after)) => Some((*after).min(RETRY_AFTER_MAX)),
        _ if failures > 1 => {
            Some((opts.retry_delay * 2u32.pow((failures - 2).min(10))).min(Duration::from_secs(30)))
        }
        _ => None,
    }
}

/// How long the app waits before it starts a download that failed with a passing reason
/// (`Error::transient`) again, for the `retried`th time (from 1, #2694). The same policy as a
/// connection's own tries (`retry_wait`), counted on from the last of them: the download's own
/// `max_retries` quick tries are over, so the wait goes on doubling from there (16 s, then 30 s);
/// a busy server's Retry-After wins.
pub fn download_retry_wait(e: &Error, retried: u32) -> Duration {
    let opts = Options::default();
    retry_wait(&opts, opts.max_retries + retried.max(1), e).unwrap_or(opts.retry_delay)
}

/// The longest wait a server's Retry-After gets.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(60);

/// How long a busy server with none of our connections open to it is tried before the download
/// stops: 5 minutes. A server that allows only a few connections to each visitor is busy then
/// with another program's (a browser's download, another download manager's) or with other
/// visitors; those usually end within minutes, and about 15 more tries (15 to 30 s apart) after
/// the first five are not enough to be banned for. Longer, the download only seems to run while
/// the user could act (close the other program, try later); what came stays in the `.part` file
/// and the download resumes from there.
pub const BUSY_GIVE_UP: Duration = Duration::from_secs(5 * 60);

/// A busy server's answers (429, 503) to one connection, as decided in #2730 (2026-12-11). While
/// any of our connections to that server is open (the server may be busy with those, as it
/// was with four other downloads in the Android test), the connection waits and asks again,
/// 1, 2, 4, 8 and 15 `retry_delay`s apart, then every 15 to 30, and at once (`OWN_END_GRACE`)
/// when one of ours ends; it never gives up. A Retry-After is waited out, up to a minute.
/// With none of ours open, the download stops once the server has stayed busy `busy_give_up`.
/// Whatever the connection had stays on disk; a refused connection gives its part back to the
/// others first, so the download goes on with the connections it has.
#[derive(Debug, Default)]
struct Busy {
    tries: u32,
    /// Since when the server has been busy with none of ours open to it.
    alone_since: Option<std::time::Instant>,
}

/// How long to wait before the next try, and whether one of our connections to the server
/// ending cuts it short.
struct BusyWait {
    most: Duration,
    wakes: bool,
}

impl Busy {
    /// The server answered: whatever comes next is a new busy spell.
    fn reset(&mut self) {
        *self = Busy::default();
    }

    /// After a busy answer from `server` (a Retry-After of `after`): the wait before the next
    /// try, or None to give up.
    fn next(&mut self, opts: &Options, server: &str, after: Option<Duration>) -> Option<BusyWait> {
        let ours = crate::hosts::own_open(server);
        if ours > 0 {
            self.alone_since = None;
        } else if self
            .alone_since
            .get_or_insert_with(std::time::Instant::now)
            .elapsed()
            >= opts.busy_give_up
        {
            return None;
        }
        self.tries += 1;
        Some(match after {
            // At least one `retry_delay`: a "Retry-After: 0" must not make a tight loop.
            Some(after) => BusyWait {
                most: after.min(RETRY_AFTER_MAX).max(opts.retry_delay),
                wakes: false,
            },
            None => BusyWait {
                most: busy_step(opts.retry_delay, self.tries),
                wakes: ours > 0,
            },
        })
    }
}

/// The wait before busy try `tries + 1`: 1, 2, 4, 8, 15 times `base`, then 15 to 30 times it,
/// spread so connections waiting together don't all ask at once.
fn busy_step(base: Duration, tries: u32) -> Duration {
    match tries {
        0 | 1 => base,
        2 => base * 2,
        3 => base * 4,
        4 => base * 8,
        5 => base * 15,
        _ => {
            let spread = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos() % 1000);
            base * 15 + base * 15 * spread / 1000
        }
    }
}

/// After one of our connections to a busy server ends, how long a waiting one gives the server
/// to see it closed before asking (a fraction of `retry_delay`).
const OWN_END_GRACE: u32 = 4;

/// Wait out `w` for a connection to `server`, cut short when one of ours to it ends.
async fn busy_wait(
    opts: &Options,
    cancel: &CancellationToken,
    server: &str,
    w: BusyWait,
) -> Result<(), Error> {
    cancellable(cancel, async {
        if !w.wakes {
            tokio::time::sleep(w.most).await;
        } else if crate::hosts::own_connection_ends(server, w.most).await {
            tokio::time::sleep(opts.retry_delay / OWN_END_GRACE).await;
        }
        Ok(())
    })
    .await
}

/// "Connection 2: server busy (503 Service Unavailable); trying again in 15 s, or as soon as
/// another connection to it ends" (the event log's English).
fn busy_event(conn: WorkerId, e: &Error, w: &BusyWait) -> String {
    let secs = w.most.as_secs_f64();
    let when = if secs >= 1.0 {
        format!("{secs:.0} s")
    } else {
        format!("{:.0} ms", secs * 1000.0)
    };
    let sooner = if w.wakes {
        ", or as soon as another of MDM's connections to it ends"
    } else {
        ""
    };
    format!(
        "Connection {}: {e}; trying again in {when}{sooner}",
        conn + 1
    )
}

/// A network error in words a user can act on: the server it was asking (#2730: after a
/// redirect, not the address the window shows), what happened and the system's deepest cause
/// ("… refused it", "No such host is known"). The server's name only, never a path or query.
fn describe_http(e: &reqwest::Error) -> String {
    use crate::fault::HttpWhat as W;
    let f = crate::fault::http_failure(e);
    let host = f.host.as_deref().unwrap_or("the server");
    let what = match f.what {
        W::TimedOut => format!("{host} did not answer in time"),
        W::NoSuchHost => format!("{host} could not be found"),
        W::Refused => format!("{host} refused the connection"),
        W::Reset => format!("the connection to {host} was reset"),
        W::Unreachable => format!("{host} could not be reached"),
        W::Lost => format!("the connection to {host} was lost while receiving data"),
        W::Secure => format!("the secure connection to {host} failed"),
        W::CannotConnect => format!("cannot connect to {host}"),
        W::Redirects => "too many redirects".to_owned(),
        W::Other => format!("the connection to {host} failed"),
    };
    match f.cause {
        Some(c) => format!("{what} ({c})"),
        None => what,
    }
}

/// A network failure outside HTTP in words a user can act on, with its cause.
fn describe_net(kind: NetKind, cause: &str) -> String {
    let what = match kind {
        NetKind::Connect => "cannot connect to the server",
        NetKind::Timeout => "the server did not answer in time",
        NetKind::Lost => "the connection was lost while receiving data",
        NetKind::Tls => "the secure connection failed",
    };
    if cause.is_empty() {
        what.to_owned()
    } else {
        format!("{what} ({cause})")
    }
}

/// "… refused it. (os error 10061)" → "… refused it".
pub(crate) fn strip_os_error_code(s: &str) -> String {
    let s = match s.rfind(" (os error ") {
        Some(i) if s.ends_with(')') => &s[..i],
        _ => s,
    };
    s.trim().trim_end_matches('.').to_owned()
}

fn enrich_cert(err: Error, seen: &crate::server::ServerSeen) -> Error {
    match err {
        Error::Certificate(mut refusal) => {
            if refusal.info.is_none() {
                refusal.info = seen.take_refused_cert().map(Box::new);
            }
            Error::Certificate(refusal)
        }
        other => other,
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        // NOT_READY, BAD_NETPATH, DEV_NOT_EXIST, NETNAME_DELETED, BAD_NET_NAME,
        // DEVICE_NOT_CONNECTED: the drive or share is gone, not a disk fault.
        #[cfg(windows)]
        if matches!(e.raw_os_error(), Some(21 | 53 | 55 | 64 | 67 | 1167)) {
            return Error::DriveGone;
        }
        // ENXIO, ENODEV (both systems); ENOMEDIUM (Linux): the device is gone.
        #[cfg(unix)]
        if matches!(e.raw_os_error(), Some(6 | 19))
            || (cfg!(target_os = "linux") && e.raw_os_error() == Some(123))
        {
            return Error::DriveGone;
        }
        match e.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Error::DiskFull,
            _ => Error::Io(Arc::new(e)),
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        if crate::tls::is_no_roots(&e) {
            return Error::NoCertificates;
        }
        if let Some(problem) = crate::tls::certificate_problem(&e) {
            return Error::Certificate(problem.into());
        }
        Error::Http(Arc::new(e))
    }
}

impl From<disk::Refusal> for Error {
    fn from(r: disk::Refusal) -> Self {
        match r {
            disk::Refusal::NoSpace { needed, free } => Error::NoSpace { needed, free },
            disk::Refusal::TooBigForFileSystem { size, file_system } => {
                Error::TooBigForDrive { size, file_system }
            }
        }
    }
}

/// The request headers to send to `to` when they were given for `from`: credentials
/// (cookies, authorization) never follow a redirect to another host or from https down to
/// http — as reqwest does while it follows the redirect itself — except between one site's own
/// hosts (`sites::same_party`: a Drive link's cookies go to Drive's file host).
pub fn scoped_headers(headers: &HeaderMap, from: &Url, to: &Url) -> HeaderMap {
    let mut h = headers.clone();
    let same_host = (from.host_str() == to.host_str()
        && from.port_or_known_default() == to.port_or_known_default())
        || sites::same_party(from, to);
    let downgrade = from.scheme() == "https" && to.scheme() != "https";
    if !same_host || downgrade {
        drop_credentials(&mut h);
    }
    h
}

/// The headers of the browser's `link` as they go on to `end`, where the browser's own download of
/// it ended (`Options::browser_final`): credentials as anywhere ([`scoped_headers`]), and the
/// Referer the browser sent there.
fn headers_at_end(headers: &HeaderMap, link: &Url, end: &Url) -> HeaderMap {
    let mut h = scoped_headers(headers, link, end);
    referer_as_browsers(&mut h, end);
    h
}

/// The Referer cut for a request to `to` as browsers cut it (strict-origin-when-cross-origin,
/// their default): the whole page to its own origin, only the page's origin to another, none from
/// https to http. A file's server may let only its site's Referer through as browsers send it,
/// and the page's address is no other site's business.
fn referer_as_browsers(headers: &mut HeaderMap, to: &Url) {
    let Some(page) = referer_of(headers) else {
        return;
    };
    if page.origin() == to.origin() {
        return;
    }
    headers.remove(header::REFERER);
    let downgrade = page.scheme() == "https" && to.scheme() != "https";
    let origin = format!("{}/", page.origin().ascii_serialization());
    if matches!(page.scheme(), "http" | "https")
        && !downgrade
        // header-text-ok: an origin in its ASCII form
        && let Ok(site) = HeaderValue::from_str(&origin)
    {
        headers.insert(header::REFERER, site);
    }
}

/// Takes the credentials out of a request's headers: the one list of them, for a request's own
/// headers ([`scoped_headers`]) and the site rules' (`ruleheaders::for_connection`).
pub(crate) fn drop_credentials(headers: &mut HeaderMap) {
    for name in [
        header::COOKIE,
        header::AUTHORIZATION,
        header::PROXY_AUTHORIZATION,
    ] {
        headers.remove(name);
    }
}

/// The addresses a POST download's redirects turned into GETs (301, 302, 303, as browsers
/// do), recorded by its client's redirect policy: requests to them afterwards are GETs too.
#[derive(Clone, Default)]
struct AsGet(Arc<Mutex<HashSet<Url>>>);

impl AsGet {
    fn contains(&self, url: &Url) -> bool {
        self.0.lock().unwrap().contains(url)
    }

    /// Following up to `MAX_REDIRECTS`, noting the method each hop leaves with.
    fn policy(&self, rules: Option<RuleHeaders>) -> reqwest::redirect::Policy {
        let seen = self.0.clone();
        reqwest::redirect::Policy::custom(move |attempt| {
            let mut seen = seen.lock().unwrap();
            // `previous` ends with the address that redirected; the first is the one asked.
            let came_as_get = attempt.previous().len() > 1
                && attempt.previous().last().is_some_and(|u| seen.contains(u));
            if came_as_get || matches!(attempt.status().as_u16(), 301..=303) {
                seen.insert(attempt.url().clone());
            } else {
                seen.remove(attempt.url());
            }
            drop(seen);
            go_on(rules.as_ref(), attempt)
        })
    }
}

/// Most HTTP redirects (301, 302, 303, 307, 308) a request follows, as browsers do (20; reqwest
/// stops at 10): download links often go through a tracker, a mirror picker and a CDN.
const MAX_REDIRECTS: usize = 20;

/// A GET's redirects, followed up to `MAX_REDIRECTS`, except one between two of a site's own
/// hosts (`sites::same_party`: Drive's `open?id=` to Docs): reqwest would drop the user's cookies
/// there, so it is left to `get`, which follows it with them.
fn get_policy(rules: Option<RuleHeaders>) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let party_hop = attempt.previous().last().is_some_and(|from| {
            from.host_str() != attempt.url().host_str() && sites::same_party(from, attempt.url())
        });
        if party_hop {
            attempt.stop()
        } else {
            go_on(rules.as_ref(), attempt)
        }
    })
}

tokio::task_local! {
    /// The requests an [`Ask`] made before the one going on now: its redirects count together.
    static ASKED: std::cell::Cell<usize>;
}

/// A redirect followed, up to `MAX_REDIRECTS` in all; one the site rules have a say in (they add
/// a header at either end) is left to [`Ask::send`], which makes the next request with the
/// headers of its own address.
fn go_on(
    rules: Option<&RuleHeaders>,
    attempt: reqwest::redirect::Attempt<'_>,
) -> reqwest::redirect::Action {
    let made = attempt.previous().len();
    let before = ASKED.try_with(std::cell::Cell::get).unwrap_or(0);
    if before + made > MAX_REDIRECTS {
        return attempt.error("too many redirects");
    }
    let by_hand = rules.is_some_and(|r| {
        let from = attempt.previous().last();
        from.is_some_and(|from| r.touch(from, attempt.url()))
    });
    if by_hand {
        let _ = ASKED.try_with(|n| n.set(before + made));
        attempt.stop()
    } else {
        attempt.follow()
    }
}

/// A download's HTTP client, with what its requests carry for their addresses' sake: they are
/// made with [`build`].
#[derive(Clone)]
pub(crate) struct Client {
    http: reqwest::Client,
    rules: Option<RuleHeaders>,
    /// The client's own record of redirects to a GET, when it sends a form (`Options::post`).
    as_get: Option<AsGet>,
}

impl Client {
    /// Where `resp` redirects, when the client left that to [`Ask::send`] (`go_on`): not between
    /// two of a site's own hosts, which `get` follows (`get_policy`).
    fn left(&self, resp: &Response) -> Option<Url> {
        let rules = self.rules.as_ref()?;
        if !matches!(resp.status().as_u16(), 301..=303 | 307 | 308) {
            return None;
        }
        let from = resp.url();
        let to = resp.headers().get(header::LOCATION)?;
        let to = from.join(std::str::from_utf8(to.as_bytes()).ok()?).ok()?;
        let party_hop = self.as_get.is_none()
            && from.host_str() != to.host_str()
            && sites::same_party(from, &to);
        (matches!(to.scheme(), "http" | "https") && !party_hop && rules.touch(from, &to))
            .then_some(to)
    }
}

/// A request about to be made ([`build`]).
pub(crate) struct Ask<'a> {
    client: &'a Client,
    url: Url,
    post: Option<Bytes>,
    /// The download's own headers.
    own: HeaderMap,
    /// What this request is about (its range, its body's type), above every other header.
    set: HeaderMap,
    site_agent: bool,
    jar: Option<&'a crate::cookies::CookieJar>,
    timeout: Option<Duration>,
}

impl Ask<'_> {
    /// This request's own header, whatever the download's or a site rule's says.
    pub(crate) fn header<V>(mut self, name: header::HeaderName, value: V) -> Self
    where
        HeaderValue: TryFrom<V>,
    {
        if let Ok(value) = HeaderValue::try_from(value) {
            self.set.insert(name, value);
        }
        self
    }

    fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub(crate) async fn send(self) -> Result<Response, reqwest::Error> {
        ASKED.scope(Default::default(), self.follow()).await
    }

    /// Asks, and follows the redirects the client leaves (`Client::left`) as it follows the
    /// others: credentials stay with their host (`scoped_headers`), a form becomes a GET where
    /// browsers make it one.
    async fn follow(mut self) -> Result<Response, reqwest::Error> {
        let mut secure = false;
        loop {
            secure |= self.url.scheme() == "https";
            let rules = self.client.rules.as_ref();
            let (mut headers, kept_back) = dress(rules, &self.url, &self.own, self.jar, secure);
            if let Some(site) = request_agent(self.site_agent, &self.url)
                && !headers.contains_key(header::USER_AGENT)
            {
                headers.insert(header::USER_AGENT, HeaderValue::from_static(site));
            }
            for (name, value) in &self.set {
                headers.insert(name, value.clone());
            }
            let logged_in = headers.contains_key(header::AUTHORIZATION);
            let http = &self.client.http;
            let mut req = match &self.post {
                Some(body) => http.post(self.url.clone()).body(body.clone()),
                None => http.get(self.url.clone()),
            }
            .headers(headers);
            if let Some(timeout) = self.timeout {
                req = req.timeout(timeout);
            }
            let req = req.build()?;
            // A login in the address itself, which its redirects keep on the same host.
            if !logged_in && let Some(login) = req.headers().get(header::AUTHORIZATION) {
                self.own.insert(header::AUTHORIZATION, login.clone());
            }
            let asked = req.url().clone();
            let resp = http.execute(req).await?;
            if let Some(rules) = rules {
                rules.answered(resp.status(), resp.headers(), kept_back);
            }
            let Some(next) = self.client.left(&resp) else {
                return Ok(resp);
            };
            let from = resp.url().clone();
            // An address the client came through by itself counts too.
            secure |= from.scheme() == "https";
            let mut as_get = matches!(resp.status().as_u16(), 301..=303) || self.post.is_none();
            if let Some(seen) = &self.client.as_get {
                as_get |= from != asked && seen.contains(&from);
                let mut seen = seen.0.lock().unwrap();
                match as_get {
                    true => seen.insert(next.clone()),
                    false => seen.remove(&next),
                };
            }
            if as_get && self.post.take().is_some() {
                for headers in [&mut self.own, &mut self.set] {
                    drop_body_headers(headers);
                }
            }
            for headers in [&mut self.own, &mut self.set] {
                *headers = scoped_headers(&scoped_headers(headers, &asked, &from), &from, &next);
            }
            self.url = next;
        }
    }
}

/// The headers that say what a request's body is: gone with it, as browsers drop them.
fn drop_body_headers(headers: &mut HeaderMap) {
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
    ] {
        headers.remove(name);
    }
}

/// The body a POST download sends to an address reached with or without a redirect to a GET
/// (`as_get`); for a GET, the body's headers go too, as browsers drop them. None: a GET.
fn post_for(opts: &Options, as_get: bool, headers: &mut HeaderMap) -> Option<Bytes> {
    let body = opts.post.clone()?;
    if !as_get {
        return Some(body);
    }
    drop_body_headers(headers);
    None
}

/// A request for `url` with `headers`: a POST with `post` as its body, else a GET. The client
/// sends the download's User-Agent (`Options::user_agent`); a site that wants a browser's gets
/// it instead when `site_agent` (`Options::site_agent`: the agent is MDM's automatic one). The
/// site rules' headers for each address it goes to are added as it goes ([`Ask::send`]).
///
/// With the download's cookie jar (#1540), the Cookie these headers carry for `url` is given to
/// it, and the jar's go instead (`client_with`: the client asks it): a cookie a server set since,
/// on this request's host or on its redirects', goes too.
pub(crate) fn build<'a>(
    client: &'a Client,
    url: Url,
    post: Option<&Bytes>,
    headers: &HeaderMap,
    site_agent: bool,
    jar: Option<&'a crate::cookies::CookieJar>,
) -> Ask<'a> {
    Ask {
        client,
        url,
        post: post.cloned(),
        own: headers.clone(),
        set: HeaderMap::new(),
        site_agent,
        jar,
        timeout: None,
    }
}

/// The User-Agent a request to `url` carries instead of the download's own: a site's browser
/// agent (`sites::user_agent`: Google Drive's hosts), only when `site_agent` (the download's is
/// MDM's automatic one, `Options::site_agent`). A browser's agent handed over with the download,
/// or one the user set, always wins.
fn request_agent(site_agent: bool, url: &Url) -> Option<&'static str> {
    site_agent.then(|| sites::user_agent(url)).flatten()
}

/// A header's text: UTF-8, else ISO-8859-1 (servers send file names either way, while
/// `HeaderValue::to_str` takes ASCII only).
fn header_text(h: &HeaderMap, name: header::HeaderName) -> Option<String> {
    let raw = h.get(name)?.as_bytes();
    Some(match std::str::from_utf8(raw) {
        Ok(s) => s.to_owned(),
        Err(_) => raw.iter().map(|&b| char::from(b)).collect(),
    })
}

/// What the server's range answers have shown so far.
const RANGES_UNKNOWN: u8 = 0;
const RANGES_YES: u8 = 1;
const RANGES_NO: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Probing,
    Downloading,
    /// Checking the finished file against its checksum.
    Verifying,
    /// A video's streams joined into its file (ffmpeg, run by yt-dlp; #736): the app's view of a
    /// video download, never an engine download's.
    Merging,
    Completing,
    /// Stopped (paused) by [`Download::cancel`] while downloading: its connections are closed,
    /// and what they received and the resume state are still being written (#1328). A disk
    /// slower than the network takes as long as it takes; the download is stopped for whoever
    /// shows it, and a new run at its place waits for it (`naming::Settling`). `Cancelled`
    /// follows once everything is saved.
    Stopping,
    Done,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug)]
pub enum ConnStatus {
    Connecting,
    Receiving,
    /// Waiting before a retry, with the last error.
    Retrying(Error),
    Finished,
    Failed(Error),
    /// Closed for good: `host` allows `cap` connections and the others fill them (learned).
    Retired {
        host: String,
        cap: u32,
    },
    /// Closed because the download's number of connections was lowered to `wanted` while it
    /// ran (#2687, [`Download::set_connections`]); what it received is kept.
    Closed {
        wanted: u32,
    },
}

#[derive(Clone, Debug)]
pub struct ConnView {
    pub id: WorkerId,
    pub downloaded: u64,
    pub status: ConnStatus,
    /// Bytes/s over the current response (0 while not receiving).
    pub speed: u64,
    /// The mirror it fetches from now (an index into [`Snapshot::mirrors`]); None: the
    /// download's own address.
    pub mirror: Option<usize>,
}

impl ConnView {
    /// Done: nothing left for it, or every byte of the download is in (#736). One still
    /// connecting, receiving or about to retry is finished; a failed or retired one keeps saying
    /// why. None receives any more.
    pub fn finish(&mut self) {
        if matches!(
            self.status,
            ConnStatus::Connecting | ConnStatus::Receiving | ConnStatus::Retrying(_)
        ) {
            self.status = ConnStatus::Finished;
        }
        self.speed = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentView {
    pub start: u64,
    pub cursor: u64,
    pub end: u64,
}

/// A point-in-time view for progress displays.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: State,
    pub url: Url,
    pub file: Option<PathBuf>,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub resumable: Option<bool>,
    pub segments: Vec<SegmentView>,
    pub connections: Vec<ConnView>,
    /// Why the download failed (state `Failed`), in English (the command line, logs).
    pub error: Option<String>,
    /// The same failure as data, for an interface that words it in its own language.
    pub failure: Option<Error>,
    /// What happened, oldest first (the last `EVENTS`): the download's event log. Never
    /// cookies or credentials.
    pub events: Vec<Event>,
    /// While a service account prepares the file's link (#44): the service, and how far it is
    /// (0 to 1) when it says. The list shows it instead of "Connecting...".
    pub at_service: Option<(String, Option<f32>)>,
    /// Where its server is, as its connections saw it (#140).
    pub server: Option<crate::Server>,
    /// How far `Verifying` (the bytes checked) or `Merging` has come, 0 to 1, when that is
    /// known (#736).
    pub finishing: Option<f64>,
    /// Done, with `Options::keep_state`: its last resume state (every byte on disk, the file's
    /// validators, its final place), for [`crate::repair::reopen`]. None when it had none (a
    /// server without ranges).
    pub kept: Option<Arc<ResumeState>>,
    /// Done, though the file doesn't match the checksum its server announced (#2064): the
    /// hash's kind. The file is kept: a server's hash may be of the object as it stores it, not
    /// of what it sent. A hash the user gave, or a published one, fails the download instead.
    pub checksum_warning: Option<crate::verify::Algo>,
    /// Its other addresses (`Options::mirrors`, #1693) and how each is doing; empty without.
    pub mirrors: Vec<crate::mirrors::MirrorView>,
}

impl Snapshot {
    /// Downloading an answer that says no length and can't be resumed (#1780): an internet
    /// radio, a camera feed, which may never end. Once something has arrived,
    /// [`Download::keep`] ends it where it is and keeps that as the finished file; a pause would
    /// throw it away. Before, there is nothing to keep, and a stop only stops it.
    pub fn endless(&self) -> bool {
        self.state == State::Downloading
            && self.size.is_none()
            && self.resumable == Some(false)
            && self.downloaded > 0
    }
}

/// One entry of a download's event log; `seq` counts up within one `Download`.
#[derive(Clone, Debug)]
pub struct Event {
    pub seq: u64,
    pub at: std::time::SystemTime,
    pub text: String,
}

/// Events kept per download.
pub const EVENTS: usize = 50;

/// What a quick look at a URL tells before downloading (for "Download File Info").
#[derive(Clone, Debug)]
pub struct ProbeInfo {
    pub final_url: Url,
    pub size: Option<u64>,
    /// Suggested local name (Content-Disposition, else URL).
    pub file_name: String,
    /// Where the server is, as the look saw it (#140).
    pub server: Option<crate::Server>,
    /// The answer was a web page (HTML the server didn't name as a file of its own): Link
    /// grabber reads an address given on its own for its links ([`page_links`], #705).
    pub web_page: bool,
}

/// One plain `GET` (or `Options::post`'s POST) to learn the final URL, size and name, through
/// the redirects `get` follows (a waiting page's look reads up to `PAGE_PEEK` of it and keeps its
/// wait); the file's own body is not read.
pub async fn probe(url: Url, headers: HeaderMap, opts: &Options) -> Result<ProbeInfo, Error> {
    probe_kept(url, headers, opts).await.map(|(info, _)| info)
}

/// The most of a site's API answer `api_info` reads (MediaFire's is a few hundred bytes a file).
const API_INFO_MAX: usize = 64 * 1024;

/// A site's API asked for a file's name and size (`sites::info_api`); None when it doesn't
/// answer, or answers something `sites::read_info` doesn't understand.
async fn api_info(client: &Client, api: Url) -> Option<Result<(String, Option<u64>), ()>> {
    let resp = build(client, api, None, &HeaderMap::new(), false, None)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    // MediaFire answers a key it doesn't know with 404 and its error in the body (110).
    if !(resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND) {
        return None;
    }
    // At most API_INFO_MAX bytes are read: a longer answer isn't one MDM understands.
    let body = read_up_to(resp, API_INFO_MAX + 1, &CancellationToken::new())
        .await
        .ok()?;
    (body.len() <= API_INFO_MAX)
        .then(|| sites::read_info(&body))
        .flatten()
}

/// The open answer of a look (`probe_kept`), for the download that follows it to read (#28): a
/// one-time link, or a host that allows one download at a time, refuses the download asking
/// again. Dropping it closes the connection.
pub struct KeptAnswer {
    /// The address asked: only a download of the same address takes it.
    url: Url,
    client: Client,
    /// The look's cookie jar, its client's (#1540): the download goes on with it.
    jar: Option<Arc<crate::cookies::CookieJar>>,
    as_get: AsGet,
    head: Head,
    body: Body,
    /// The browser-like connection it came through, when only that one got past the site's
    /// bot check (#668): the download goes on with it.
    browser: Option<Arc<crate::browserlike::Browser>>,
    /// The User-Agent it got through with, when only MDM's own name got past the site's bot
    /// check (#1422): the download goes on under it.
    own_agent: Option<String>,
    headers: HeaderMap,
    took: Duration,
    at: std::time::Instant,
    /// The service's direct link it was asked at (#44), with its connection cap and name.
    unlocked: Option<crate::unlock::Unlocked>,
    /// What its client learnt of the server (#140): the download goes on with it.
    seen: Arc<crate::server::ServerSeen>,
    /// The look's host refused it over one IP family and answered over the other (#1660): the
    /// download goes on over that one, and says so in its log.
    family: Option<FamilySwitch>,
    /// It came from where the browser's download ended (`Target::at_browser_final`).
    at_browser_final: bool,
}

impl std::fmt::Debug for KeptAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeptAnswer")
            .field("url", &self.url.as_str())
            .field("status", &self.head.status)
            .field("browser_like", &self.browser.is_some())
            .finish_non_exhaustive()
    }
}

/// How long a kept answer is worth taking: a server ends an idle connection after a while,
/// and the download then asks again (as when it isn't kept).
const KEEP_ANSWER_FOR: Duration = Duration::from_secs(15 * 60);

/// `probe`, keeping its answer open when its body is the file from byte 0 (200, or 206 from
/// 0), for `Download::start_with`. Not for FTP, whose look is a separate command.
///
/// A link the browser handed over that is refused (`link_refused`: a one-time link its own
/// download spent, an ebook site's `/dl/`, #2358) is looked at where the browser's download ended
/// (`Options::browser_final`), once, as the download's first request is (#630): the file's own
/// name and size, and its answer kept for the download, which then asks nothing again. When
/// that is refused too, the link's own refusal is the one told.
pub async fn probe_kept(
    url: Url,
    headers: HeaderMap,
    opts: &Options,
) -> Result<(ProbeInfo, Option<KeptAnswer>), Error> {
    let e = match look_at(url.clone(), headers.clone(), opts).await {
        Err(e) if link_refused(&e) => e,
        looked => return looked,
    };
    let other = opts
        .browser_final
        .clone()
        .filter(|o| *o != url && supported(o) && !crate::ftp::is_ftp(o));
    let Some(other) = other.filter(|_| opts.unlocker.is_none()) else {
        return Err(e);
    };
    // As the download asks it: the link's cookies and logins only if it is the same site; the
    // browser's cookies for its host from the jar (#1540).
    let mut headers = headers_at_end(&headers, &url, &other);
    post_for(opts, true, &mut headers);
    let once = Options {
        browser_final: None,
        post: None,
        ..opts.clone()
    };
    match look_at(other, headers, &once).await {
        // The download of the link reads it (`run_fresh` takes an answer kept for its address).
        Ok((info, kept)) => {
            if let Some(k) = &kept
                && opts.post.is_some()
            {
                k.as_get.0.lock().unwrap().insert(info.final_url.clone());
            }
            let kept = kept.map(|k| KeptAnswer {
                url,
                at_browser_final: true,
                ..k
            });
            Ok((info, kept))
        }
        Err(other @ (Error::Cancelled | Error::Adapter(_))) => Err(other),
        Err(_) => Err(e),
    }
}

/// One look at `url` (`probe_kept`), without asking where the browser's download ended.
async fn look_at(
    url: Url,
    headers: HeaderMap,
    opts: &Options,
) -> Result<(ProbeInfo, Option<KeptAnswer>), Error> {
    let cancel = CancellationToken::new();
    let (info, kept, _) = probe_kept_with(url, headers, opts, false, &cancel).await?;
    Ok((info, kept))
}

/// What a waiting download expects when checking a candidate fresh address
/// ([`check_fresh_address`]).
#[derive(Clone, Debug, Default)]
pub struct FreshExpect {
    pub state_file: Option<PathBuf>,
    pub size: Option<u64>,
    pub file_name: String,
    pub expected_type: Option<String>,
}

/// Why a candidate fresh address did not match the waiting download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreshMismatch {
    WebPage,
    Size { expected: u64, got: u64 },
    Validators,
}

/// Outcome of [`check_fresh_address`].
pub enum FreshCheck {
    Match {
        final_url: Url,
        size: Option<u64>,
        kept: Option<Box<KeptAnswer>>,
    },
    Mismatch(FreshMismatch),
}

/// Verify a candidate fresh address (`url`) against an existing download's saved resume state (or
/// known row size/type) before replacing its address: checks it is not a web page, and that its
/// size and server validators (when the site gives them) match the existing file.
pub async fn check_fresh_address(
    url: Url,
    headers: HeaderMap,
    opts: &Options,
    expect: FreshExpect,
) -> Result<FreshCheck, Error> {
    let cancel = CancellationToken::new();
    let saved = match expect.state_file {
        Some(path) => tokio::task::spawn_blocking(move || ResumeState::load(&path).ok())
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let (want_size, mut want_validators, web_page_ok) = match &saved {
        Some(s) => (
            Some(s.size),
            Some(s.validators.clone()),
            expects_web_page(&s.dest, s.content_type.as_deref()),
        ),
        None => (
            expect.size,
            None,
            expects_web_page(
                Path::new(&expect.file_name),
                expect.expected_type.as_deref(),
            ),
        ),
    };
    if let Some(v) = &mut want_validators
        && opts.ignore_mtime
    {
        v.last_modified = None;
    }
    let mut probe_opts = opts.clone();
    probe_opts.expected_size = None;
    probe_opts.expected_type = None;

    let range_zero = saved.is_some();
    let probed = match probe_kept_with(
        url.clone(),
        headers.clone(),
        &probe_opts,
        range_zero,
        &cancel,
    )
    .await
    {
        Err(Error::Status(StatusCode::RANGE_NOT_SATISFIABLE)) if range_zero => {
            probe_kept_with(url, headers, &probe_opts, false, &cancel).await
        }
        other => other,
    };
    let (info, kept, theirs) = match probed {
        Ok(got) => got,
        Err(Error::GotWebPage) if !web_page_ok => {
            return Ok(FreshCheck::Mismatch(FreshMismatch::WebPage));
        }
        Err(e) => return Err(e),
    };
    if info.web_page && !web_page_ok {
        return Ok(FreshCheck::Mismatch(FreshMismatch::WebPage));
    }
    if let (Some(expected), Some(got)) = (want_size, info.size)
        && got != expected
    {
        return Ok(FreshCheck::Mismatch(FreshMismatch::Size { expected, got }));
    }
    if let Some(ours) = &want_validators {
        let same_len = want_size.is_some() && info.size == want_size;
        if !validators_match(ours, &theirs, &info.final_url, same_len) {
            return Ok(FreshCheck::Mismatch(FreshMismatch::Validators));
        }
    }
    Ok(FreshCheck::Match {
        final_url: info.final_url,
        size: info.size,
        kept: kept.map(Box::new),
    })
}

/// Whether `theirs` (validators offered by a candidate fresh link at `at`) is compatible with
/// `ours` (the validators recorded for the bytes already on disk). When the server offers no
/// validators on the response, `run_resume` still verifies the file via `If-Range` and byte
/// overlap.
pub(crate) fn validators_match(
    ours: &Validators,
    theirs: &Validators,
    at: &Url,
    same_len: bool,
) -> bool {
    match ours.same_digest(&theirs.digests) {
        Some(false) => return false,
        Some(true) => return true,
        None => {}
    }
    if is_other_server_copy(ours, theirs, at, same_len) {
        return true;
    }
    // A copy whose bytes were compared with the download's and found the same (`vet_copy`: a CDN
    // whose servers each keep their own copy) counts as the download's own.
    let known_date = |d: &String| ours.knows_date(d);
    if let (Some(_), Some(b)) = (&ours.etag, &theirs.etag) {
        // Another CDN node behind the same download may issue its own ETag for the same file
        // when length and Last-Modified agree (`per_node_etag`).
        return ours.knows_etag(b)
            || (same_len && theirs.last_modified.as_ref().is_some_and(known_date));
    }
    ours.last_modified.is_none() || theirs.last_modified.as_ref().is_none_or(known_date)
}

async fn probe_kept_with(
    url: Url,
    headers: HeaderMap,
    opts: &Options,
    range_zero: bool,
    cancel: &CancellationToken,
) -> Result<(ProbeInfo, Option<KeptAnswer>, Validators), Error> {
    if crate::ftp::is_ftp(&url) {
        let site = crate::ftp::Site::new(&url, &headers, opts)?;
        let facts = cancellable(cancel, site.check()).await?;
        let validators = Validators {
            last_modified: facts.modified.map(httpdate::fmt_http_date),
            ..Default::default()
        };
        return Ok((
            ProbeInfo {
                file_name: naming::file_name(None, &url),
                final_url: url,
                size: facts.size,
                server: None,
                web_page: false,
            },
            None,
            validators,
        ));
    }
    // A cookie jar of its own (#1540), which the download takes on with the kept answer.
    let opts = &opts.with_jar();
    let as_get = AsGet::default();
    // Through a service account (#44): its direct link is looked at instead, without the host's
    // cookies or logins.
    let unlocked = unlock_origin(opts, &url, None, cancel).await?;
    let (target, mut headers) = match &unlocked {
        Some(u) => (u.url.clone(), HeaderMap::new()),
        None => (url.clone(), headers),
    };
    if range_zero {
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-0"));
    }
    let seen = Arc::new(crate::server::ServerSeen::default());
    // #1422: MDM's own name, when the site's bot check let only it through earlier this
    // session: asked so at once; otherwise the last try, after the browser-like connection.
    let own = own_agent(opts, &headers).filter(|_| unlocked.is_none());
    let remembered = own.clone().filter(|_| crate::agent::own_for(&target));
    let as_own = remembered.clone().map(|own| speaking_own(opts, own));
    let first_opts = as_own.as_ref().unwrap_or(opts);
    let client = client(first_opts, &target, &as_get, &seen)?;
    let expects = expects_other_file(
        opts.expected_type.as_deref(),
        opts.expected_size,
        None,
        &url,
    );
    // Where the look asked, and with what: asked again there if the site refuses (#668).
    let (asked_at, asked_with) = (target.clone(), headers.clone());
    // A site's API tells the file's name and size without the web page its bot check watches
    // (MediaFire's, #2029): asked first; an answer it can't read goes on to the page.
    if unlocked.is_none()
        && opts.post.is_none()
        && let Some(api) = sites::info_api(&target)
        && let Some(said) = api_info(&client, api).await
    {
        return match said {
            Ok((file_name, size)) => Ok((
                ProbeInfo {
                    final_url: url,
                    size,
                    file_name,
                    server: None,
                    web_page: false,
                },
                None,
                // The site's API gives no validators: the resume's own checks stand.
                Validators::default(),
            )),
            // No such file, as the site says it: the look's 404, not a page named `file`.
            Err(()) => Err(Error::Status(StatusCode::NOT_FOUND)),
        };
    }
    // #1778: a site rule asks the way a browser connects from the first request.
    let early = match unlocked.is_none() {
        true => browser_at_once(opts, &target, &headers, expects, |_| {}, cancel).await?,
        false => None,
    };
    let mut family = None;
    let (mut client, mut own_agent) = (client, remembered);
    let (head, body, browser, mut headers, took) = if let Some((b, answer, switch)) = early {
        family = switch;
        let (head, body, headers, took) = answer;
        (head, body, Some(b), headers, took)
    } else {
        let own_name = match unlocked.is_none() {
            true => {
                let given = as_own.is_some().then_some(opts);
                OwnName::new(first_opts, given, &target, &headers, &as_get, &seen, None)?
            }
            false => None,
        };
        let ask = || {
            let own = own_name.as_ref();
            let get = get_or_as_own(&client, &target, &headers, first_opts, expects, cancel, own);
            noting_refuser(get)
        };
        let (mut asked, mut by) = ask().await;
        // #3470: cut off without an answer, a look asks again too: only the second time tells a
        // server that closes on browsers from a network that lost a connection.
        // Not after a remembered name was given up: the address was asked once more already.
        if own_name.as_ref().is_some_and(|o| !o.given) && matches!(&asked, Err(e) if cut_off(e)) {
            (asked, by) = ask().await;
        }
        let through = own_name.and_then(OwnName::through);
        let first_opts = through.as_ref().map_or(first_opts, |(o, _)| o);
        if let Some((o, through)) = &through {
            client = through.clone();
            own_agent = own.clone().filter(|own| *own == o.user_agent);
        }
        // #1660: a 403 that may be this IP family's is asked once over the other one, as the
        // download's first request is (`FirstAsk::at`).
        let look = Look {
            url: &target,
            headers: &headers,
            as_get: &as_get,
            seen: &seen,
            expects,
        };
        let (looked, asked) = look
            .over_other_family(first_opts, client.clone(), asked, by, &mut family)
            .await?;
        // A browser's User-Agent refused (#372): asked once more as MDM, and over the other family
        // too when it is refused so again (a site that refuses both at once).
        let (got, asked) = match asked {
            Err(e) if agent_refused(&e) && first_opts.agent_fallback.is_some() => {
                let mut plain = opts.clone();
                plain.user_agent = opts.agent_fallback.clone().unwrap_or_default();
                let client = self::client(&plain, &target, &as_get, &seen)?;
                let (asked, by) = noting_refuser(get(
                    &client,
                    target.clone(),
                    headers.clone(),
                    opts.post.as_ref(),
                    plain.site_agent(),
                    expects,
                    plain.cookie_jar.as_deref(),
                    cancel,
                ))
                .await;
                let _ = e;
                look.over_other_family(&plain, client, asked, by, &mut family)
                    .await?
            }
            asked => (looked, asked),
        };
        client = got;
        match asked {
            Ok((resp, headers, took)) => (Head::of(&resp), Body::Http(resp), None, headers, took),
            // #668: the site refused MDM's connection as a program's (`refused_as_a_program`):
            // looked at once more the way a browser connects, its answer kept for the download
            // (which then asks no more).
            Err(e) if refused_as_a_program(&e) && unlocked.is_none() && opts.post.is_none() => {
                if own_agent.take().is_some() {
                    // Remembered, but no longer let through: learnt again next time.
                    crate::agent::forget_own(&asked_at);
                }
                match browser_ask(opts, &asked_at, &asked_with, expects, cancel).await {
                    Ok((b, (head, body, headers, took), switch)) => {
                        family = switch;
                        (head, body, Some(b), headers, took)
                    }
                    Err(other @ (Error::Cancelled | Error::Adapter(_))) => return Err(other),
                    // #1422: refused that way too; once more under MDM's own name, the last try.
                    Err(_) => match own.filter(|_| as_own.is_none()) {
                        Some(own) => {
                            let o = speaking_own(opts, own.clone());
                            client = self::client(&o, &asked_at, &as_get, &seen)?;
                            let (resp, headers, took) = get(
                                &client,
                                asked_at.clone(),
                                asked_with,
                                None,
                                o.site_agent(),
                                expects,
                                o.cookie_jar.as_deref(),
                                cancel,
                            )
                            .await
                            .map_err(|other| match other {
                                Error::Cancelled | Error::Adapter(_) => other,
                                _ => e,
                            })?;
                            crate::agent::remember_own(&asked_at);
                            own_agent = Some(own);
                            (Head::of(&resp), Body::Http(resp), None, headers, took)
                        }
                        None => return Err(e),
                    },
                }
            }
            Err(e) => return Err(enrich_cert(e, &seen)),
        }
    };
    // Whichever connection it came through, the browser-like one too (#954).
    seen.answered(&head);
    let final_url = head.url.clone();
    let (size, from_zero) = match head.status {
        StatusCode::PARTIAL_CONTENT => {
            let (start, _, total) = parse_content_range(&head.headers)?;
            (total, start == 0)
        }
        StatusCode::OK => (head.len, true),
        _ => (head.len, false),
    };
    // No larger than a page where the browser's file is larger than any (#1460): said here, before
    // anything is saved.
    if let Some(sent) = size {
        not_the_file(opts.expected_size, sent)?;
    }
    let full_body = from_zero && (!range_zero || head.status == StatusCode::OK);
    let probe_name = name_for(&head, None, unlocked.as_ref(), opts);
    // A page where a file that never is one was expected, whatever type it came as (#701).
    let body = if full_body && never_a_page(opts.expected_type.as_deref(), &probe_name) {
        not_a_page(body, cancel).await?
    } else {
        body
    };
    let body = if full_body {
        not_short_text_for_binary(
            body,
            &head.headers,
            size,
            opts.expected_type.as_deref(),
            opts.expected_size,
            &probe_name,
            cancel,
        )
        .await?
    } else {
        body
    };
    // A name its address and the server leave untyped: the bytes' type, when they are the
    // file's first (#800).
    let (body, sniffed) = if full_body && names_by_bytes(&head, unlocked.as_ref()) {
        sniff_body(body, cancel).await?
    } else {
        (body, None)
    };
    let file_name = name_for(&head, sniffed, unlocked.as_ref(), opts);
    let validators = Validators {
        digests: digests_of(&head.headers),
        ..Validators::from_response(
            header_str(&head.headers, header::ETAG),
            header_str(&head.headers, header::LAST_MODIFIED),
            header_str(&head.headers, header::DATE),
            head.url.host_str(),
        )
    };
    let info = ProbeInfo {
        final_url,
        size: size.or(unlocked.as_ref().and_then(|u| u.size)),
        file_name,
        server: seen.get(),
        web_page: is_web_page(&head.headers) && !named(&head.headers),
    };
    headers.remove(header::RANGE);
    let kept = full_body.then(|| KeptAnswer {
        url,
        client,
        jar: opts.cookie_jar.clone(),
        seen,
        family,
        as_get,
        head,
        body,
        browser,
        own_agent,
        headers,
        took,
        at: std::time::Instant::now(),
        unlocked,
        at_browser_final: false,
    });
    Ok((info, kept, validators))
}

/// A client for requests to `url`'s server that aren't downloads (a debrid service's API, #44):
/// the same proxy, DNS and network adapter as `opts`' downloads.
/// Its callers give each request's headers themselves: no site rule's are added.
pub fn http_client(opts: &Options, url: &Url) -> Result<reqwest::Client, Error> {
    let opts = Options {
        rule_headers: None,
        ..opts.clone()
    };
    asking_client(&opts, url).map(|client| client.http)
}

/// [`http_client`] for requests made as a download's ([`build`]): with the site rules' headers.
pub(crate) fn asking_client(opts: &Options, url: &Url) -> Result<Client, Error> {
    client(
        &opts.without_jar(),
        url,
        &AsGet::default(),
        &Default::default(),
    )
}

/// A client for one request to `url`'s server, as [`http_client`]'s, that follows no redirect
/// and adds no `Referer` of its own: its caller follows each hop itself, with a client for that
/// hop's server (its proxy and adapter checks are that server's), and decides which of its
/// headers go there (the browser's quality menu reading a stream's manifest, mdm-tools'
/// `manifest`: the browser's cookie never reaches another server).
pub fn hop_client(opts: &Options, url: &Url) -> Result<reqwest::Client, Error> {
    client_with(
        &opts.without_jar(),
        url,
        &AsGet::default(),
        &Default::default(),
        false,
    )
    .map(|client| client.http)
}

/// The file's name: the server's (Content-Disposition), else the service's (#44), else the
/// address's, typed by the server's `Content-Type` or the bytes' own type (`sniffed`), and named
/// by the page's title when the address names nothing (#695, #800: [`naming::answer_name`]).
fn name_for(
    head: &Head,
    sniffed: Option<&str>,
    unlocked: Option<&crate::unlock::Unlocked>,
    opts: &Options,
) -> String {
    let cd = header_text(&head.headers, header::CONTENT_DISPOSITION);
    match (&cd, unlocked.and_then(|u| u.file_name.as_deref())) {
        (None, Some(name)) if !name.trim().is_empty() => naming::sanitize(name),
        _ => naming::answer_name(
            &head.url,
            &naming::Answer {
                disposition: cd.as_deref(),
                content_type: header_str(&head.headers, header::CONTENT_TYPE),
                sniffed,
                title: opts.page_title.as_deref(),
            },
        ),
    }
}

/// Whether the answer's first bytes are needed for its name (`name_for`): it is named by its
/// address, whose name doesn't say the file's type, and neither does the server (#800).
fn names_by_bytes(head: &Head, unlocked: Option<&crate::unlock::Unlocked>) -> bool {
    let cd = header_text(&head.headers, header::CONTENT_DISPOSITION);
    let service = unlocked
        .and_then(|u| u.file_name.as_deref())
        .is_some_and(|n| !n.trim().is_empty());
    !(cd.is_none() && service)
        && naming::needs_sniff(
            &head.url,
            cd.as_deref(),
            header_str(&head.headers, header::CONTENT_TYPE),
        )
}

/// The type `body`'s first bytes show ([`naming::sniff`]), and the body that still gives them:
/// read up to [`naming::SNIFF_BYTES`] (less at its end).
async fn sniff_body(
    body: Body,
    cancel: &CancellationToken,
) -> Result<(Body, Option<&'static str>), Error> {
    let (body, seen) = peek(body, naming::SNIFF_BYTES, cancel).await?;
    Ok((body, naming::sniff(&seen)))
}

/// `opts.unlocker`'s direct link for `url` (#44), noted in the event log (never the link
/// itself): None without an unlocker, for a form's POST, or when the service declines the host.
async fn unlock_origin(
    opts: &Options,
    url: &Url,
    shared: Option<&Shared>,
    cancel: &CancellationToken,
) -> Result<Option<crate::unlock::Unlocked>, Error> {
    let Some(u) = &opts.unlocker else {
        return Ok(None);
    };
    if opts.post.is_some() || !matches!(url.scheme(), "http" | "https") {
        return Ok(None);
    }
    unlock_noted(u, url, shared, cancel).await.map_err(|fault| {
        Error::Refused(Refusal::Service {
            service: u.name().to_owned(),
            fault,
        })
    })
}

/// `u`'s link for `url`, its waits told in the event log and the list's status ("40% at
/// TorBox") meanwhile, and the link it gave noted (never the link itself).
async fn unlock_noted(
    u: &Arc<dyn crate::unlock::Unlocker>,
    url: &Url,
    shared: Option<&Shared>,
    cancel: &CancellationToken,
) -> Result<Option<crate::unlock::Unlocked>, crate::unlock::ServiceFault> {
    let note = |s: String, progress: Option<f32>| {
        if let Some(sh) = shared {
            sh.event(s);
            sh.view.lock().unwrap().at_service = Some((u.name().to_owned(), progress));
        }
    };
    let out = u.unlock(url, &note, cancel).await;
    if let Some(sh) = shared {
        sh.view.lock().unwrap().at_service = None;
        if let Ok(Some(x)) = &out {
            sh.event(u.noted(x));
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub path: PathBuf,
    pub size: u64,
    /// The file doesn't match the checksum its server announced, and is kept all the same
    /// (#2064, [`Snapshot::checksum_warning`]).
    pub checksum_warning: Option<crate::verify::Algo>,
    /// The server never said the file's size, not even asked again: whether all of it arrived
    /// couldn't be checked (#2222; its log says so).
    pub size_unchecked: bool,
}

/// A running download.
pub struct Download {
    shared: Arc<Shared>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<Result<Outcome, Error>>,
}

impl Download {
    /// Start downloading in the background. Must be called inside a Tokio runtime.
    pub fn start(req: Request, opts: Options) -> Download {
        Download::start_with(req, opts, None)
    }

    /// `start`, connection 1 reading `kept` (a look's open answer, `probe_kept`) instead of
    /// asking again, when it is the same address's and recent (`KEEP_ANSWER_FOR`).
    pub fn start_with(req: Request, opts: Options, kept: Option<KeptAnswer>) -> Download {
        Download::spawn(req.url.clone(), move |shared, cancel| {
            let sh = shared.clone();
            let (opts, rules) = opts.for_a_job();
            let body = async move {
                after_clearing(req.dest.folder(), &cancel).await?;
                after_settling(&req.dest, &cancel).await?;
                if crate::ftp::is_ftp(&req.url) {
                    run_fresh_ftp(req, opts, sh, cancel).await
                } else {
                    run_fresh(req, opts, sh, cancel, kept).await
                }
            };
            run(body, rules, shared)
        })
    }

    /// Continue a paused, cancelled or crashed download from its state file
    /// (`state::state_path(dest)`). `headers` are sent on every request (cookies etc. are not
    /// stored in the state file).
    pub fn resume(
        state_file: PathBuf,
        headers: HeaderMap,
        opts: Options,
    ) -> Result<Download, Error> {
        // A removed drive or offline share: say so (the data is still there for later).
        if let Some(dir) = state_file.parent().filter(|d| !d.as_os_str().is_empty())
            && !dir.is_dir()
        {
            return Err(Error::DestinationUnavailable(dir.to_owned()));
        }
        let saved = ResumeState::load(&state_file).map_err(Error::BadState)?;
        // The bytes on disk from the first snapshot, not only once the run has read the state
        // again: a watcher's speed (the command line's) doesn't count them as new (#1872).
        let on_disk = saved.downloaded();
        Ok(Download::spawn_showing(
            saved.url.clone(),
            on_disk,
            move |shared, cancel| {
                let (opts, rules) = opts.for_a_job();
                run(
                    run_resume(saved, state_file, headers, opts, shared.clone(), cancel),
                    rules,
                    shared,
                )
            },
        ))
    }

    /// [`Download::resume`] when there is a resume state at `state_file`, else `req` from the
    /// start ([`Download::start_with`], `kept` its look's answer), as the download's own task
    /// finds on the disk: the caller never waits for it. A folder on a network share that doesn't
    /// answer, or a drive waking up, holds this download only, not the caller (the app's window:
    /// found with #1170). A state that is there but can't be resumed fails it, as
    /// [`Download::resume`] would, and the data stays for later: it is never started over.
    /// Until the disk has answered, it shows `shown` bytes (what the caller shows of it); a start
    /// from scratch then shows 0, unless its folder isn't there (a drive unplugged: its data may
    /// still be on it).
    pub fn resume_or_start(
        state_file: PathBuf,
        req: Request,
        opts: Options,
        kept: Option<KeptAnswer>,
        shown: u64,
    ) -> Download {
        Download::spawn_showing(req.url.clone(), shown, move |shared, cancel| {
            let sh = shared.clone();
            let (opts, rules) = opts.for_a_job();
            let body = async move {
                after_clearing(req.dest.folder(), &cancel).await?;
                after_settling(&req.dest, &cancel).await?;
                let look = {
                    let state_file = state_file.clone();
                    tokio::task::spawn_blocking(move || Found::look(&state_file))
                };
                let found = tokio::select! {
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                    found = look => found.unwrap_or_else(|e| {
                        Found::State(Err(format!("{}: {e}", state_file.display())))
                    }),
                };
                match found {
                    Found::State(Ok(saved)) => {
                        run_resume(*saved, state_file, req.headers, opts, sh, cancel).await
                    }
                    Found::State(Err(e)) => Err(Error::BadState(e)),
                    Found::Unavailable(dir) => Err(Error::DestinationUnavailable(dir)),
                    Found::Nothing { folder } => {
                        if folder {
                            sh.view.lock().unwrap().downloaded = 0;
                        }
                        if crate::ftp::is_ftp(&req.url) {
                            run_fresh_ftp(req, opts, sh, cancel).await
                        } else {
                            run_fresh(req, opts, sh, cancel, kept).await
                        }
                    }
                }
            };
            run(body, rules, shared)
        })
    }

    /// [`Download::start_with`] under a name still to be numbered (`req.dest`, a
    /// [`Destination::Free`]), unless the download was at that name already (#1705): a resume
    /// state at `state_file` for the same address is its own, left by a run whose caller never
    /// got to keep the name it took (MDM killed, or crashed, before its list was saved). It is
    /// resumed then, as [`Download::resume`] would. Numbering the name past its own part file
    /// would start the download over as "name (1)" and leave the part behind.
    ///
    /// Any other state there (another address's, or one that doesn't read) is someone else's,
    /// and the name is numbered past it as before. The disk is looked at on the download's task,
    /// never the caller's (#743). The caller makes sure no other download of its own is at that
    /// name: two downloads of one address would otherwise both take the one state.
    pub fn start_or_resume_own(
        state_file: PathBuf,
        req: Request,
        opts: Options,
        kept: Option<KeptAnswer>,
    ) -> Download {
        Download::spawn(req.url.clone(), move |shared, cancel| {
            let sh = shared.clone();
            let (opts, rules) = opts.for_a_job();
            let body = async move {
                after_clearing(req.dest.folder(), &cancel).await?;
                after_settling(&req.dest, &cancel).await?;
                let look = {
                    let state_file = state_file.clone();
                    tokio::task::spawn_blocking(move || Found::look(&state_file))
                };
                let found = tokio::select! {
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                    found = look => found.ok(),
                };
                match found {
                    Some(Found::State(Ok(saved))) if saved.url == req.url => {
                        sh.event("Continuing the download this name was left by");
                        run_resume(*saved, state_file, req.headers, opts, sh, cancel).await
                    }
                    _ if crate::ftp::is_ftp(&req.url) => run_fresh_ftp(req, opts, sh, cancel).await,
                    _ => run_fresh(req, opts, sh, cancel, kept).await,
                }
            };
            run(body, rules, shared)
        })
    }

    fn spawn<F, Fut>(url: Url, f: F) -> Download
    where
        F: FnOnce(Arc<Shared>, CancellationToken) -> Fut,
        Fut: Future<Output = Result<Outcome, Error>> + Send + 'static,
    {
        Download::spawn_showing(url, 0, f)
    }

    /// [`Download::spawn`], its snapshot showing `downloaded` bytes until the run says.
    fn spawn_showing<F, Fut>(url: Url, downloaded: u64, f: F) -> Download
    where
        F: FnOnce(Arc<Shared>, CancellationToken) -> Fut,
        Fut: Future<Output = Result<Outcome, Error>> + Send + 'static,
    {
        let cancel = CancellationToken::new();
        let shared = Arc::new(Shared {
            view: Mutex::new(Snapshot {
                state: State::Probing,
                url,
                file: None,
                size: None,
                downloaded,
                resumable: None,
                segments: Vec::new(),
                connections: Vec::new(),
                error: None,
                failure: None,
                events: Vec::new(),
                server: None,
                at_service: None,
                finishing: None,
                kept: None,
                checksum_warning: None,
                mirrors: Vec::new(),
            }),
            seen: Default::default(),
            planner: Mutex::new(None),
            limiter: Limiter::new(None),
            best_speed: Default::default(),
            received: Default::default(),
            link: Default::default(),
            disk_held: Default::default(),
            flushing: Default::default(),
            ceiling: std::sync::atomic::AtomicU64::new(HOLD_MAX),
            held: Default::default(),
            checked: Default::default(),
            settle: Default::default(),
            sequential: Default::default(),
            keep: CancellationToken::new(),
            kept: Default::default(),
            mirrors: Default::default(),
            decode: Default::default(),
            wanted: Default::default(),
            diag: Default::default(),
        });
        let task = tokio::spawn(f(shared.clone(), cancel.clone()));
        Download {
            shared,
            cancel,
            task,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared.snapshot()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Stop and keep (#1780): an endless answer ([`Snapshot::endless`]) ends where it is, and
    /// what arrived becomes the finished file, as if the server had ended it there (named, in its
    /// folder, `Done`). Any other download is stopped as [`Download::cancel`] stops it. Whether
    /// it keeps.
    pub fn keep(&self) -> bool {
        if self.shared.view.lock().unwrap().endless() {
            self.shared.keep.cancel();
            true
        } else {
            self.cancel();
            false
        }
    }

    /// Change this download's speed limit (bytes/s, None = unlimited) while it runs.
    pub fn set_speed_limit(&self, rate: Option<u64>) {
        self.shared.limiter.set(rate);
    }

    pub fn speed_limit(&self) -> Option<u64> {
        self.shared.limiter.get()
    }

    /// Change how many connections this download keeps open while it runs (#2687), from 1 to
    /// [`MAX_CONNECTIONS_UNLOCKED`]: lowered, the highest-numbered ones close as soon as they
    /// have written what they received (their parts go to the others); raised, more open at
    /// once, within what its server is known to allow. A download not under way yet starts
    /// with it.
    pub fn set_connections(&self, n: u32) {
        let n = n.clamp(1, MAX_CONNECTIONS_UNLOCKED);
        if self.shared.wanted.set(n) {
            self.shared.event(format!(
                "Connections: {n} wanted, changed while downloading"
            ));
        }
    }

    /// How many connections it keeps open now: as [`Download::set_connections`] set it, else
    /// its options' number once its connections started (None before).
    pub fn connections(&self) -> Option<u32> {
        self.shared.wanted.get()
    }

    /// Fetch the rest of the file from its start onward (Preview: played while it downloads).
    /// shortcut: not saved in the resume state, so a resumed download goes back to the usual order.
    pub fn set_sequential(&self, on: bool) {
        self.shared.sequential.store(on, Ordering::Relaxed);
        if let Some(p) = self.shared.planner.lock().unwrap().as_mut() {
            p.set_sequential(on);
        }
    }

    pub async fn wait(mut self) -> Result<Outcome, Error> {
        self.wait_mut().await
    }

    /// Like [`Self::wait`], but borrow the task so a `select!` can still take snapshots and
    /// cancel the download. Safe to drop between polls. Take the result only once.
    pub async fn wait_mut(&mut self) -> Result<Outcome, Error> {
        match (&mut self.task).await {
            Ok(r) => r,
            Err(e) if e.is_cancelled() => Err(Error::Cancelled),
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }
}

/// What [`Download::resume_or_start`] finds on the disk.
enum Found {
    /// A resume state, or why the one there doesn't read.
    State(Result<Box<ResumeState>, String>),
    /// A state whose folder isn't there (a removed drive or an offline share).
    Unavailable(PathBuf),
    /// No state: started from scratch. `folder`: its folder is there.
    Nothing { folder: bool },
}

impl Found {
    /// The look [`Download::resume`] and its caller made, on the thread that may wait.
    fn look(state_file: &Path) -> Found {
        let dir = state_file.parent().filter(|d| !d.as_os_str().is_empty());
        if !state_file.exists() {
            return Found::Nothing {
                folder: dir.is_none_or(Path::is_dir),
            };
        }
        if let Some(dir) = dir
            && !dir.is_dir()
        {
            return Found::Unavailable(dir.to_owned());
        }
        Found::State(ResumeState::load(state_file).map(Box::new))
    }
}

/// Download `url` to `path` and wait for it: MDM's own downloads that aren't in the list (its
/// helpers, its updates, a crash report's symbols) use the engine like every download. An
/// earlier attempt cut off at `path` resumes; `progress(done, total)` while it runs.
pub async fn fetch(
    url: Url,
    path: &Path,
    opts: Options,
    progress: impl Fn(u64, Option<u64>),
) -> Result<Outcome, Error> {
    fetch_while(url, path, opts, |done, total| {
        progress(done, total);
        true
    })
    .await
}

/// [`fetch`], told how far it is (`go_on(done, total)`, as `progress`) and stopped
/// ([`Error::Cancelled`]) as soon as `go_on` answers false: a file of a known size refused once
/// the server announces another size, or once more than that arrived (checked every 150 ms).
pub async fn fetch_while(
    url: Url,
    path: &Path,
    opts: Options,
    go_on: impl Fn(u64, Option<u64>) -> bool,
) -> Result<Outcome, Error> {
    let state = crate::state::state_path(path);
    let fresh = || {
        Download::start(
            Request {
                url: url.clone(),
                headers: HeaderMap::new(),
                dest: Destination::File(path.to_owned()),
            },
            opts.clone(),
        )
    };
    // A saved state for another address (an earlier release's file) is not resumed.
    let dl = match crate::state::ResumeState::load(&state) {
        Ok(saved) if saved.url == url => {
            Download::resume(state, HeaderMap::new(), opts.clone()).unwrap_or_else(|_| fresh())
        }
        _ => fresh(),
    };
    loop {
        let s = dl.snapshot();
        if !go_on(s.downloaded, s.size) {
            dl.cancel();
            let _ = dl.wait().await;
            return Err(Error::Cancelled);
        }
        if matches!(s.state, State::Done | State::Failed | State::Cancelled) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    dl.wait().await
}

struct Shared {
    view: Mutex<Snapshot>,
    /// What the download's client learnt of its server (#140); the look's when it went on
    /// from the look's answer.
    seen: std::sync::OnceLock<Arc<crate::server::ServerSeen>>,
    planner: Mutex<Option<Planner>>,
    limiter: Limiter,
    /// The best speed one connection of this download sustained (`yardstick`), bytes/s: what a good
    /// connection to this server does, the yardstick for shedding (with `link`, `shed_bar`).
    best_speed: std::sync::atomic::AtomicU64,
    /// Bytes every connection of this download received (claimed), for `link`.
    received: std::sync::atomic::AtomicU64,
    /// What the connections bring together (`note_link`).
    link: Mutex<LinkMeter>,
    /// When a connection last stood still for the disk for `DISK_HELD` or longer (`Pace`).
    disk_held: Mutex<Option<std::time::Instant>>,
    /// The resume state's flush is running (`save_state`): it holds the part file's writes, and
    /// the connections may fill up to `ceiling` meanwhile (`hold_budget`).
    flushing: std::sync::atomic::AtomicBool,
    /// The most this download holds in memory for the disk (`hold_ceiling`), as of the last
    /// save tick.
    ceiling: std::sync::atomic::AtomicU64,
    /// Bytes received and claimed but not yet written, in the connections' buffers: shown as
    /// downloaded (they are), but never saved as such.
    held: std::sync::atomic::AtomicU64,
    /// While `Verifying`: the bytes of the finished file checked so far (#736).
    checked: Arc<std::sync::atomic::AtomicU64>,
    /// Stopped and still writing (`State::Stopping`): its place waits for it until `run` has
    /// let go of everything (#1328).
    settle: Mutex<Option<naming::Settling>>,
    /// Fetch from the start onward (Preview), for a planner made after it was asked.
    sequential: std::sync::atomic::AtomicBool,
    /// [`Download::keep`]: an endless answer ends where it is (`single_stream`).
    keep: CancellationToken,
    /// It did: what arrived is the file, short of whatever a checksum was for.
    kept: std::sync::atomic::AtomicBool,
    /// Its mirrors (#1693): empty until the connections start, and for a download without.
    mirrors: Mutex<Vec<crate::mirrors::Slot>>,
    /// The content codings its answer came with, undone once every byte is in (#2643,
    /// [`decode_part`]): empty for a file sent as it is (or kept compressed, `coding::plan`).
    decode: Mutex<Vec<crate::coding::Coding>>,
    /// How many connections it keeps open, changed while it runs (#2687,
    /// [`Download::set_connections`]), and which are open.
    wanted: crate::wanted::Wanted,
    /// Bounded request/answer summary, written to `Options::report_dir` if a mismatch stops a
    /// resume.
    diag: Diag,
}

/// Bounded request/response summary kept for a mismatch report; never bodies or request headers.
#[derive(Default)]
struct Diag {
    /// Only a resume that may leave a report notes anything (`run_resume`): any other download
    /// reads its bytes at no cost for it.
    on: AtomicBool,
    responses: Mutex<std::collections::VecDeque<serde_json::Value>>,
    mismatches: Mutex<Vec<serde_json::Value>>,
}

const DIAG_RESPONSES: usize = 64;
const DIAG_MISMATCHES: usize = 8;
const DIAG_EVENTS: usize = 24;

impl Diag {
    fn response(&self, conn: Option<WorkerId>, from: u64, to: u64, head: &Head) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let h = &head.headers;
        let text = |name: header::HeaderName| header_text(h, name);
        let entry = serde_json::json!({
            "host": head.url.host_str(),
            "range": [from, to],
            "status": head.status.as_u16(),
            "http": head.version,
            "conn": conn,
            "peer_ip": head.from.map(|a| a.ip().to_string()),
            "peer_port": head.from.map(|a| a.port()),
            "content_range": text(header::CONTENT_RANGE),
            "content_length": head.len,
            "etag": text(header::ETAG),
            "last_modified": text(header::LAST_MODIFIED),
        });
        let mut q = self.responses.lock().unwrap();
        if q.len() >= DIAG_RESPONSES {
            q.pop_front();
        }
        q.push_back(entry);
    }

    fn begin(&self, conn: WorkerId) -> DiagRead<'_> {
        DiagRead {
            diag: self,
            conn,
            bytes: 0,
            crc: self.on.load(Ordering::Relaxed).then(crc32fast::Hasher::new),
        }
    }

    fn end(&self, conn: WorkerId, bytes: u64, crc: u32) {
        let mut q = self.responses.lock().unwrap();
        if let Some(entry) = q.iter_mut().rev().find(|e| {
            e.get("conn").and_then(serde_json::Value::as_u64) == Some(conn as u64)
                && e.get("bytes").is_none()
        }) {
            entry["bytes"] = serde_json::json!(bytes);
            entry["checksum"] = serde_json::json!(format!("crc32:{crc:08x}"));
        }
    }

    fn mismatch(&self, kind: &str, at: u64, from: u64, to: u64, detail: serde_json::Value) {
        let mut m = self.mismatches.lock().unwrap();
        if m.len() >= DIAG_MISMATCHES {
            m.remove(0);
        }
        m.push(serde_json::json!({
            "kind": kind,
            "at": at,
            "from": from,
            "to": to,
            "detail": detail,
        }));
    }
}

/// Counts the body bytes and checksum of one response; records them when the body is dropped.
struct DiagRead<'a> {
    diag: &'a Diag,
    conn: WorkerId,
    bytes: u64,
    /// None when nothing is noted.
    crc: Option<crc32fast::Hasher>,
}

impl DiagRead<'_> {
    fn feed(&mut self, chunk: &[u8]) {
        if let Some(crc) = &mut self.crc {
            self.bytes += chunk.len() as u64;
            crc.update(chunk);
        }
    }
}

impl Drop for DiagRead<'_> {
    fn drop(&mut self) {
        if let Some(crc) = self.crc.take() {
            self.diag.end(self.conn, self.bytes, crc.finalize());
        }
    }
}

impl Shared {
    /// Leave the report of a resume of `state_file` that a mismatch stopped in `dir`.
    fn write_diag(&self, state_file: &Path, dir: &Path) {
        let Ok(saved) = ResumeState::load(state_file) else {
            return;
        };
        let responses: Vec<serde_json::Value> = self
            .diag
            .responses
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect();
        let mismatches: Vec<serde_json::Value> = self.diag.mismatches.lock().unwrap().clone();
        let events: Vec<String> = {
            let v = self.view.lock().unwrap();
            v.events
                .iter()
                .rev()
                .take(DIAG_EVENTS)
                .rev()
                .map(|e| e.text.chars().take(240).collect())
                .collect()
        };
        let segments: Vec<serde_json::Value> = saved
            .segments
            .iter()
            .map(|s| serde_json::json!({"start": s.start, "cursor": s.cursor, "end": s.end}))
            .collect();
        let report = serde_json::json!({
            "version": 1,
            "state": {
                "size": saved.size,
                "downloaded": saved.downloaded(),
                "segments": segments,
            },
            "mismatches": mismatches,
            "responses": responses,
            "events": events,
        });
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            crate::report::write(dir, state_file, &bytes);
        }
    }
}

impl Shared {
    /// Stopped while downloading to `dest` (#1328): the connections are closing, and the download
    /// says so at once; what they received and the resume state are written after, and the
    /// place is held for that long (`naming::settling`).
    fn stopping(&self, dest: &Path) {
        let mut v = self.view.lock().unwrap();
        if v.state != State::Downloading {
            return;
        }
        v.state = State::Stopping;
        drop(v);
        *self.settle.lock().unwrap() = Some(naming::settling(dest));
        self.event("Stopped");
    }

    fn snapshot(&self) -> Snapshot {
        let mut s = self.view.lock().unwrap().clone();
        s.server = self.seen.get().and_then(|seen| seen.get());
        if let Some(p) = self.planner.lock().unwrap().as_ref() {
            s.downloaded = p.downloaded() + self.held.load(Ordering::Relaxed);
            s.segments = p
                .segments()
                .iter()
                .map(|g| SegmentView {
                    start: g.start,
                    cursor: g.cursor,
                    end: g.end,
                })
                .collect();
        }
        if s.state == State::Verifying
            && let Some(size) = s.size.filter(|n| *n > 0)
        {
            let checked = self.checked.load(Ordering::Relaxed);
            s.finishing = Some((checked as f64 / size as f64).min(1.0));
        }
        s.mirrors = self
            .mirrors
            .lock()
            .unwrap()
            .iter()
            .map(crate::mirrors::Slot::view)
            .collect();
        s
    }

    /// `n` more bytes of connection `id` are in the file: its count, and its mirror's when it
    /// fetches from one.
    fn received(&self, id: WorkerId, n: u64) {
        let mut mirror = None;
        self.conn(id, |c| {
            c.downloaded += n;
            mirror = c.mirror;
        });
        if let Some(i) = mirror
            && let Some(m) = self.mirrors.lock().unwrap().get_mut(i)
        {
            m.bytes += n;
        }
    }

    fn set_state(&self, state: State) {
        self.view.lock().unwrap().state = state;
    }

    /// Every byte is in (#736): while the file is checked and named, no connection shows one
    /// on its way (one stopped with the others still said "Receiving data...").
    fn every_byte_in(&self) {
        for c in &mut self.view.lock().unwrap().connections {
            c.finish();
        }
    }

    /// Add to the event log.
    fn event(&self, text: impl Into<String>) {
        let mut v = self.view.lock().unwrap();
        let seq = v.events.last().map_or(1, |e| e.seq + 1);
        if v.events.len() >= EVENTS {
            v.events.remove(0);
        }
        v.events.push(Event {
            seq,
            at: std::time::SystemTime::now(),
            text: text.into(),
        });
    }

    fn conn(&self, id: WorkerId, f: impl FnOnce(&mut ConnView)) {
        let mut v = self.view.lock().unwrap();
        let i = match v.connections.iter().position(|c| c.id == id) {
            Some(i) => i,
            None => {
                v.connections.push(ConnView {
                    id,
                    downloaded: 0,
                    status: ConnStatus::Connecting,
                    speed: 0,
                    mirror: None,
                });
                v.connections.len() - 1
            }
        };
        f(&mut v.connections[i]);
    }

    fn with_planner<T>(&self, f: impl FnOnce(&mut Planner) -> T) -> T {
        f(self
            .planner
            .lock()
            .unwrap()
            .as_mut()
            .expect("planner exists while workers run"))
    }
}

/// The address ranges are fetched from, with the headers for it. `generation` counts switches.
#[derive(Clone)]
struct Target {
    url: Url,
    headers: HeaderMap,
    /// A POST download's body for this address (None: GET; see `post_for`).
    post: Option<Bytes>,
    generation: u64,
    /// A mirror's address (#1693): its index in `Shared::mirrors`. None: the download's own.
    mirror: Option<usize>,
    /// Where the browser's own download of the link ended (`Options::browser_final`), not where
    /// the link led MDM: its headers are the browser's there ([`headers_at_end`]).
    at_browser_final: bool,
}

/// After asking the original address didn't help, how long until it may be asked again.
const REFRESH_EVERY: Duration = Duration::from_secs(120);

/// How long a connection a fresh address refused waits for the others' answers from it.
const OTHERS_ANSWERS: Duration = Duration::from_secs(5);

/// A range request on its way, from its sending until its answer is judged (`Ctx::asking`).
struct Asking<'a>(&'a Ctx, u64);

impl<'a> Asking<'a> {
    fn new(ctx: &'a Ctx, target: &Target) -> Self {
        ctx.asking.lock().unwrap().push(target.generation);
        Asking(ctx, target.generation)
    }
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        let mut asking = self.0.asking.lock().unwrap();
        if let Some(i) = asking.iter().position(|g| *g == self.1) {
            asking.swap_remove(i);
        }
        drop(asking);
        self.0.asked.notify_waiters();
    }
}

/// The refreshes of a download's target so far (`Ctx::refresh_target`).
#[derive(Default)]
struct Refreshes {
    /// When asking the origin last failed to help.
    failed_at: Option<std::time::Instant>,
    /// When it last gave a new target.
    switched_at: Option<std::time::Instant>,
}

/// What every connection needs to fetch a segment.
struct Ctx {
    /// The download's client: every connection's requests go through its pool.
    client: Client,
    /// The file's version; each range request's `If-Range` is chosen from them.
    validators: Mutex<Validators>,
    /// Where ranges come from now (after redirects); switched when it expires.
    target: Mutex<Target>,
    /// The address the user gave and its headers, when it redirected, or the page its site gives
    /// the target on (`origin_of`): asked again when the target expires.
    origin: Option<(Url, HeaderMap)>,
    /// When asking the origin last failed to help (one refresh at a time; after a failure,
    /// none for `REFRESH_EVERY`), and when it last gave a new target.
    refreshed: tokio::sync::Mutex<Refreshes>,
    /// The newest target generation a range request was answered on, plus one (0: none yet):
    /// a target a refresh gave that was refused before answering once isn't refreshed again
    /// at once (`refresh_target`).
    answered: std::sync::atomic::AtomicU64,
    /// The range requests on their way: the generation of each one's target ([`Asking`]).
    asking: Mutex<Vec<u64>>,
    /// Signalled when one of them is over.
    asked: tokio::sync::Notify,
    size: u64,
    file: Arc<File>,
    opts: Options,
    shared: Arc<Shared>,
    /// Stops the connections: a stop asked for (`stop`), every byte in, or a fatal error.
    cancel: CancellationToken,
    /// The download asked to stop ([`Download::cancel`]): `cancel`'s parent.
    stop: CancellationToken,
    /// `RANGES_*`: learned from the first range answer.
    ranges: AtomicU8,
    /// The first answer advertised ranges (`Accept-Ranges: bytes`, or a 206): a full answer to
    /// a range request with the same ETag is then an edge that missed the range this time, not
    /// a server without ranges (#136).
    advertised: bool,
    /// Further connections wait for a range answer (`range_answered`): a POST whose server
    /// hasn't shown yet that it takes ranges (`Options::post`).
    wait_for_ranges: bool,
    /// Signalled by every 206 answer.
    range_answered: tokio::sync::Notify,
    /// Signalled when a download without a digest learns its version's from a validated part
    /// (`digest_agrees`): an answer from another copy waits for it (`await_digest`, #1577).
    digest_learned: tokio::sync::Notify,
    /// The address whose copy is known to be the download's file (`Ctx::vouched`).
    vouched: Mutex<Vouched>,
    /// The comparison of what is on disk with a new address's copy (`compare_kept`), one at a
    /// time. None: none under way.
    comparing: tokio::sync::Mutex<Option<Comparing>>,
    /// The bytes it has compared: a connection that failed since they grew did get on.
    compared: std::sync::atomic::AtomicU64,
    /// One comparison of another copy with the download's at a time (`vet_copy`,
    /// #2730): the connections that meet it meanwhile wait for its outcome.
    vetting: tokio::sync::Mutex<()>,
    /// Where a POST download's redirects turned into GETs (refreshing the target).
    as_get: AsGet,
    /// The file itself is a web page; otherwise an HTML answer is a sign-in wall or an error.
    web_page_ok: bool,
    /// The file is a kind whose bytes never start as a web page's ([`never_a_page`], #701): a
    /// whole answer that does is the site's page, whatever type it came as.
    never_page: bool,
    /// An FTP download's server and its idle sessions (else HTTP through `client`).
    ftp: Option<Arc<crate::ftp::Site>>,
    /// The browser-like connection every request goes through instead of `client`, when only it
    /// got past the site's bot check (#668).
    browser: Option<Arc<crate::browserlike::Browser>>,
    /// A resumed download has no probe to tell how long the server takes to answer: its first
    /// answer does (`Ctx::answered_in`).
    answer_time_unknown: AtomicBool,
    /// When the probe's answer came (None for a resume, which has none). The first connection
    /// reads on in its body once the part file is ready, which can take seconds (a phone's
    /// shared storage), and what the server sent meanwhile is read in a burst: its pace counts
    /// from here (`receive`), over the time those bytes took to come (#2547).
    probe_answered: Option<std::time::Instant>,
}

/// How many comparisons with new addresses (`compare_kept`) are begun while nothing new gets on
/// the disk. A site may give links that each end before the comparison does: without an end to it
/// the download asked for link after link for ever.
const COMPARISONS: u32 = 5;

/// How far a comparison with a new address (`compare_kept`) got: a connection that takes it over
/// after a failure goes on there, and so does the next address when it gives the same copy.
struct Comparing {
    /// The target's generation.
    generation: u64,
    /// The pieces left, the next one last.
    left: Vec<(u64, u64)>,
    /// The marks every answer compared so far carried: the copy they came from. Empty when they
    /// had none, or not the same ones. None: no answer yet.
    marks: Option<Validators>,
    /// The bytes on disk when it began.
    on_disk: u64,
    /// The comparisons begun with this much on disk, this one included.
    begun: u32,
    /// It is another copy: the connections that waited for the outcome don't ask again.
    differs: bool,
}

/// Which of the download's addresses is known to give the file its bytes on disk are of.
struct Vouched {
    /// The generation of the target it is known of, plus one (0: none yet).
    generation: u64,
    /// Where the bytes on disk came from, after redirects (`ResumeState::bytes_from`).
    bytes_from: Option<Url>,
    /// The download's marks were changed for a new address's answer (`other_server_copy`,
    /// `per_node_etag`): they tell nothing of the bytes on disk until those were compared, and
    /// aren't saved before.
    doubtful: bool,
    /// The marks of the copy a comparison last found the same (empty: it had none): the next
    /// address that gives that copy isn't compared again.
    marks: Validators,
}

impl Vouched {
    /// `from`: where the bytes on disk came from; `known` when the first target is that address.
    fn new(from: Option<Url>, known: bool) -> Vouched {
        Vouched {
            generation: u64::from(known),
            bytes_from: from,
            doubtful: false,
            marks: Validators::default(),
        }
    }
}

/// An answer's body coming in: an HTTP response, or an FTP transfer.
pub(crate) enum Body {
    Http(Response),
    Ftp(crate::ftp::Transfer),
    /// An answer to the browser-like connection (#668, `crate::browserlike`).
    #[cfg_attr(not(feature = "browser-connection"), allow(dead_code))]
    Browser(crate::browserlike::Stream),
    /// A body whose first bytes were read already (to know the file's type, #800): they come
    /// first, then the rest.
    Prefixed(Option<bytes::Bytes>, Box<Body>),
}

impl Body {
    /// The next bytes; None at the end.
    async fn chunk(&mut self) -> Result<Option<bytes::Bytes>, Error> {
        match self {
            // A body's error carries no address of its own: the answer's, so its words name the
            // server (#2730).
            Body::Http(r) => match r.chunk().await {
                Ok(c) => Ok(c),
                Err(e) if e.url().is_none() => Err(e.with_url(r.url().clone()).into()),
                Err(e) => Err(e.into()),
            },
            Body::Ftp(t) => t.chunk().await,
            Body::Browser(b) => b.chunk().await,
            Body::Prefixed(first, rest) => match first.take().filter(|b| !b.is_empty()) {
                Some(b) => Ok(Some(b)),
                None => Box::pin(rest.chunk()).await,
            },
        }
    }

    /// The bytes it will carry, if known.
    fn len(&self) -> Option<u64> {
        match self {
            Body::Http(r) => r.content_length(),
            Body::Ftp(t) => t.expected(),
            Body::Browser(b) => b.len(),
            // An HTTP answer's length is what is left of it, so the bytes peeked out of it are
            // added back; the others' stays the whole body's, the peeked bytes in it.
            Body::Prefixed(first, rest) if rest.counts_down() => rest
                .len()
                .map(|n| n.saturating_add(first.as_ref().map_or(0, |b| b.len() as u64))),
            Body::Prefixed(_, rest) => rest.len(),
        }
    }

    /// Does [`Body::len`] fall as the body is read? An HTTP answer's does (hyper counts down
    /// its Content-Length); FTP's and the browser-like connection's are set when it opens.
    fn counts_down(&self) -> bool {
        match self {
            Body::Http(_) => true,
            Body::Ftp(_) | Body::Browser(_) => false,
            Body::Prefixed(_, rest) => rest.counts_down(),
        }
    }

    /// Done with it, at its end or before: its connection may serve the next request.
    async fn done(self, at_end: bool) {
        match self {
            // Read the end of the body so the connection goes back to the pool.
            Body::Http(mut r) => {
                if !at_end {
                    let _ = r.chunk().await;
                }
            }
            Body::Ftp(t) => t.done(at_end).await,
            // As an HTTP answer's: its connection goes back to be asked again (`browserlike`).
            Body::Browser(mut b) => {
                if !at_end {
                    let _ = b.chunk().await;
                }
            }
            Body::Prefixed(_, rest) => Box::pin(rest.done(at_end)).await,
        }
    }
}

/// What the engine reads of an HTTP answer's head, from either client (reqwest's, or the
/// browser-like one's, #668).
#[derive(Clone, Debug)]
pub(crate) struct Head {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    /// Where the answer came from, its redirects followed.
    pub(crate) url: Url,
    pub(crate) len: Option<u64>,
    /// The address that sent it: the server's, or the proxy's when one carried the request
    /// (`crate::server`, #954).
    pub(crate) from: Option<std::net::SocketAddr>,
    /// HTTP version the server answered with (for mismatch diagnostics).
    pub(crate) version: String,
}

impl Head {
    fn of(resp: &Response) -> Head {
        Head {
            status: resp.status(),
            headers: resp.headers().clone(),
            url: resp.url().clone(),
            len: resp.content_length(),
            from: resp.remote_addr(),
            version: format!("{:?}", resp.version()),
        }
    }
}

impl Ctx {
    /// A resumed download's first answer came `took` after it was asked: as the probe's does
    /// for a new download, it sets how long a pending connection is given before another takes
    /// its part, and how soon a part is too close to its end to split. Left at its floor, a
    /// resume on a server 150 ms away split its last parts down to slivers.
    fn answered_in(&self, took: Duration) {
        if self.answer_time_unknown.swap(false, Ordering::SeqCst) {
            let wait = (took * PREEMPT_TTFB).max(PREEMPT_MIN);
            self.shared.with_planner(|p| p.set_preempt_after(wait));
        }
    }

    fn target(&self) -> Target {
        self.target.lock().unwrap().clone()
    }

    /// The download's own address now, when `target` is one it had before.
    fn newest(&self, target: &Target) -> Target {
        let now = self.target.lock().unwrap();
        match now.generation > target.generation {
            true => now.clone(),
            false => target.clone(),
        }
    }

    /// Where connection `id` fetches its next part (#1693): None for the download's own
    /// address, else a mirror in use (`mirrors::source_for`).
    fn source_for(&self, id: WorkerId) -> Option<usize> {
        let m = self.shared.mirrors.lock().unwrap();
        if m.is_empty() {
            return None;
        }
        let in_use: Vec<usize> = (0..m.len()).filter(|i| m[*i].in_use()).collect();
        crate::mirrors::source_for(id, &in_use)
    }

    /// Mirror `i`'s address, with its own headers only (`mirrors::mirror_headers`).
    fn mirror_target(&self, i: usize) -> Option<Target> {
        let m = self.shared.mirrors.lock().unwrap();
        let slot = m.get(i)?;
        Some(Target {
            url: slot.url.clone(),
            headers: slot.headers.clone(),
            post: None,
            generation: 0,
            mirror: Some(i),
            at_browser_final: false,
        })
    }

    /// Address for connection `id`: a mirror still in use (`source_for`), or the download's own.
    fn target_for(&self, id: WorkerId) -> Target {
        self.source_for(id)
            .and_then(|i| self.mirror_target(i))
            .unwrap_or_else(|| self.target())
    }

    /// Whether mirror `i` is still in use (`mirrors::Slot::in_use`).
    fn mirror_in_use(&self, i: usize) -> bool {
        self.shared
            .mirrors
            .lock()
            .unwrap()
            .get(i)
            .is_some_and(crate::mirrors::Slot::in_use)
    }

    /// A part from mirror `i` came whole: its failures start over.
    fn mirror_answered(&self, i: usize) {
        if let Some(m) = self.shared.mirrors.lock().unwrap().get_mut(i) {
            m.failures = 0;
        }
    }

    /// Mirror `i` failed with `e`: dropped at once when it sent another file, refused or its
    /// link is dead (`mirrors::drops_at_once`), else after `mirrors::TRIES` failures in a row.
    /// The download goes on from its other sources; the part it had goes to them.
    fn mirror_failed(&self, i: usize, e: &Error) {
        // Said while the mirrors are held, so the log reads in the order it was decided (two
        // connections failing at once). The view's lock is never held while taking this one.
        let mut m = self.shared.mirrors.lock().unwrap();
        let Some(slot) = m.get_mut(i).filter(|s| s.in_use()) else {
            return;
        };
        slot.failures += 1;
        let why = crate::mirrors::drops_at_once(e).or_else(|| {
            (slot.failures >= crate::mirrors::TRIES)
                .then(|| crate::mirrors::MirrorProblem::Failed(e.clone()))
        });
        let host = crate::mirrors::place(&slot.url);
        match why {
            Some(why) => {
                slot.state = crate::mirrors::MirrorState::Dropped(why);
                self.shared.event(format!(
                    "Mirror {host}: {e}; no more parts from it ({} came from it)",
                    disk::human(slot.bytes)
                ));
            }
            None => self
                .shared
                .event(format!("Mirror {host}: {e}; trying it again")),
        }
    }

    /// Whether `generation`'s address answered a range request; when none did yet, once those on
    /// their way to it are over. A link good for a few requests refuses one connection while its
    /// answers to the others are still coming, and a refusal is often the quicker one.
    async fn gave_a_part(&self, generation: u64) -> bool {
        let answered = || self.answered.load(Ordering::SeqCst) > generation;
        let wait = async {
            loop {
                let over = self.asked.notified();
                tokio::pin!(over);
                over.as_mut().enable();
                if answered() || !self.asking.lock().unwrap().contains(&generation) {
                    return;
                }
                over.await;
            }
        };
        tokio::select! {
            _ = tokio::time::timeout(OTHERS_ANSWERS, wait) => {}
            _ = self.cancel.cancelled() => {}
        }
        answered()
    }

    /// After `generation`'s address answered as a dead link: ask the original address for
    /// today's target (once for all connections, at most every `REFRESH_EVERY`) and switch to
    /// it if it is the same file. True when there is a newer target to retry with.
    async fn refresh_target(&self, generation: u64) -> bool {
        // No original address to ask (the address the user gave is the expired one, and no
        // site's rules know its page): the page it was started from may list it again (#2739).
        if self.origin.is_none() && pages_of(&self.opts, &self.target_headers()).is_empty() {
            return false;
        }
        let mut refreshes = self.refreshed.lock().await;
        if self.target.lock().unwrap().generation != generation {
            return true; // another connection already switched
        }
        // Signed links may live minutes while the download takes hours: refresh as often as
        // that helps, but after an unhelpful refresh wait before asking again.
        if refreshes
            .failed_at
            .is_some_and(|t| t.elapsed() < REFRESH_EVERY)
        {
            return false;
        }
        // The target the last refresh gave, refused before it answered one range: the site
        // gives links it then refuses (an account's limit, a link bound elsewhere). Asking its
        // page again at once would only repeat that, connection after connection: an unhelpful
        // refresh, waited out as one.
        if generation > 0
            && refreshes
                .switched_at
                .is_some_and(|t| t.elapsed() < REFRESH_EVERY)
            && !self.gave_a_part(generation).await
        {
            self.shared.event(
                "The fresh address was refused before it gave any of the file; not asking again for now",
            );
            refreshes.failed_at = Some(std::time::Instant::now());
            return false;
        }
        let current = self.target.lock().unwrap().url.clone();
        let mut found = match &self.origin {
            Some((origin, headers)) => refresh_final_url(
                &self.client,
                origin,
                headers,
                self.opts.post.as_ref(),
                self.opts.site_agent(),
                self.size,
                &self.cancel,
                self.opts.unlocker.as_ref(),
                &self.shared,
                self.opts.cookie_jar.as_deref(),
            )
            .await
            .filter(|(u, _)| *u != current)
            .map(|f| (f, false)),
            None => None,
        };
        if found.is_none() && self.opts.post.is_none() {
            found = self
                .fresh_from_page(&current)
                .await
                .filter(|(u, _)| *u != current)
                .map(|f| (f, true));
        }
        let Some(((url, mut headers), from_page)) = found else {
            refreshes.failed_at = Some(std::time::Instant::now());
            return false;
        };
        refreshes.failed_at = None;
        refreshes.switched_at = Some(std::time::Instant::now());
        self.shared.event(if from_page {
            format!(
                "The address stopped working; the page it came from gives the same file at {}",
                url.host_str().unwrap_or("?")
            )
        } else {
            format!(
                "The address stopped working; the original address now leads to {}",
                url.host_str().unwrap_or("?")
            )
        });
        let post = post_for(&self.opts, self.as_get.contains(&url), &mut headers);
        let mut t = self.target.lock().unwrap();
        t.headers = headers;
        t.post = post;
        t.url = url;
        t.at_browser_final = false;
        t.generation += 1;
        true
    }

    /// The headers the download asks its target with now.
    fn target_headers(&self) -> HeaderMap {
        self.target.lock().unwrap().headers.clone()
    }

    /// A fresh address for `old`, the expired target, from the page the download was started
    /// from (#2739): the browser's tab, then its Referer (`pages_of`), asked again (its own
    /// cookies only: credentials are scoped to each host). The link it lists to the same file
    /// (`sites::same_file_link`) is taken once it answers with the same file's size
    /// ([`refresh_final_url`]); a page that lists none, or a link to another file, gives nothing.
    async fn fresh_from_page(&self, old: &Url) -> Option<(Url, HeaderMap)> {
        let headers = self.target_headers();
        let jar = self.opts.cookie_jar.as_deref();
        for page in pages_of(&self.opts, &self.opts.headers_at(old, &headers)) {
            // The original address's own page was asked already (origin).
            if page == *old
                || !matches!(page.scheme(), "http" | "https")
                || self.origin.as_ref().is_some_and(|(o, _)| {
                    o[..url::Position::AfterQuery] == page[..url::Position::AfterQuery]
                })
            {
                continue;
            }
            let at_page = scoped_headers(&headers, old, &page);
            let Some((text, read_at)) =
                page_text(&self.client, &page, at_page, jar, &self.cancel).await
            else {
                continue;
            };
            let Some(link) = sites::same_file_link(&text, &read_at, old) else {
                continue;
            };
            // The download's own headers, scoped from its address to the new link: a link back on
            // the file's host keeps its Authorization, which the page's (another host's) lost.
            let at_link = scoped_headers(&headers, old, &link);
            if let Some(found) = refresh_final_url(
                &self.client,
                &link,
                &at_link,
                None,
                self.opts.site_agent(),
                self.size,
                &self.cancel,
                None,
                &self.shared,
                jar,
            )
            .await
            {
                return Some(found);
            }
        }
        None
    }

    /// Whether the copy at `target`, one of the download's own addresses, is known to be the
    /// file its bytes on disk are of. An address it goes on from isn't at first (a resume's, or
    /// where a redirect or a page leads now): where its first answer comes from or the marks it
    /// carries say so (`tells_same`), else a comparison does (`compare_kept`).
    fn vouched(&self, target: &Target) -> bool {
        self.opts.verify_overlap == 0 || self.vouched.lock().unwrap().generation > target.generation
    }

    /// The copy at `target` is the download's file; its answer came from `at` (after redirects).
    /// `marks`: its marks, when a comparison said so.
    fn vouch(&self, target: &Target, at: &Url, marks: Option<Validators>) {
        let mut v = self.vouched.lock().unwrap();
        if v.generation <= target.generation {
            v.generation = target.generation + 1;
            v.bytes_from = Some(at.clone());
            v.doubtful = false;
            if let Some(marks) = marks {
                v.marks = marks;
            }
        }
    }

    /// Whether the first answer from `target` may tell its copy for the download's by itself:
    /// the bytes on disk came from that very address, or the download has marks. When neither,
    /// the parts wait for the comparison, and one connection asks.
    fn may_tell(&self, target: &Target) -> bool {
        {
            let vouched = self.vouched.lock().unwrap();
            if vouched.marks != Validators::default() {
                return true;
            }
            if vouched.doubtful {
                return false;
            }
            if vouched.bytes_from.as_ref() == Some(&target.url) {
                return true;
            }
        }
        let v = self.validators.lock().unwrap();
        v.etag.is_some() || v.last_modified.is_some() || !v.digests.is_empty() || v.by_copies()
    }

    /// Whether an answer from a new address is of the download's file: it came from the address
    /// the bytes on disk came from (an address that redirects may lead elsewhere now), or it
    /// carries the file's marks (`same_marks`) or those of the copy a comparison found the same.
    fn tells_same(&self, answer: &PartAnswer) -> bool {
        answer.same
            || self.holds_from(&answer.at)
            || (self.vouched.lock().unwrap().marks).same_copy(&answer.marks)
    }

    /// Whether the bytes on disk came from `at`, where an answer came from.
    fn holds_from(&self, at: &Url) -> bool {
        let v = self.vouched.lock().unwrap();
        !v.doubtful && v.bytes_from.as_ref() == Some(at)
    }

    /// Whether an answer carries the marks of the download's file: its digest, else its ETag, else
    /// its date when one of the two has no ETag (two ETags that differ are two copies, whatever
    /// their date). Asked before the answer teaches the download anything (`digest_agrees`). An
    /// `If-Range` answered with a part says nothing by itself: some servers ignore it.
    fn same_marks(&self, head: &Head) -> bool {
        if self.vouched.lock().unwrap().doubtful {
            return false;
        }
        let v = self.validators.lock().unwrap();
        if let Some(same) = v.same_digest(&digests_of(&head.headers)) {
            return same;
        }
        match header_str(&head.headers, header::ETAG).map(str::trim) {
            Some(e) if !crate::state::is_strong_etag(e) => return false,
            Some(e) if v.knows_etag(e) => return true,
            Some(_) if v.etag.is_some() => return false,
            _ => {}
        }
        header_str(&head.headers, header::LAST_MODIFIED).is_some_and(|d| v.knows_date(d))
    }

    /// Whether ranges work, learned from the first answer that tells; true when this one did.
    fn learn_ranges(&self, yes: bool) -> bool {
        let v = if yes { RANGES_YES } else { RANGES_NO };
        let learned = self
            .ranges
            .compare_exchange(RANGES_UNKNOWN, v, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if learned {
            self.shared.view.lock().unwrap().resumable = Some(yes);
        }
        learned
    }
}

/// What a download asks again for today's target when `target` stops working (`Ctx::origin`),
/// with its headers: `given`, the address the user gave, when it led elsewhere; else the page a
/// site gives `target` on when its file addresses expire (`sites::origin`: MediaFire's, #952;
/// Rapidgator's, one of `pages`), credentials kept to their host. None for a browser-like
/// download: asked again through MDM's own connection, which the site's bot check refuses, it
/// keeps the address it has (#668).
fn origin_of(
    given: &Url,
    headers: &HeaderMap,
    target: &Url,
    browser_like: bool,
    pages: &[Url],
) -> Option<(Url, HeaderMap)> {
    if browser_like {
        return None;
    }
    // An address that expires is no origin itself once a fresh one took its place (#2730).
    match sites::origin(given, pages) {
        Some(page) => {
            let headers = scoped_headers(headers, given, &page);
            Some((page, headers))
        }
        None if given != target => Some((given.clone(), headers.clone())),
        None => None,
    }
}

/// A web page's text, `PAGE_PEEK` bytes of it at most, and where it was answered (after its
/// redirects): for [`Ctx::fresh_from_page`]. None: not a page (another file), or not reachable.
async fn page_text(
    client: &Client,
    page: &Url,
    headers: HeaderMap,
    jar: Option<&crate::cookies::CookieJar>,
    cancel: &CancellationToken,
) -> Option<(String, Url)> {
    let (mut resp, _, _) = get(
        client,
        page.clone(),
        headers,
        None,
        false,
        false,
        jar,
        cancel,
    )
    .await
    .ok()?;
    let html = header_text(resp.headers(), header::CONTENT_TYPE)
        .is_some_and(|t| t.to_ascii_lowercase().contains("html"));
    if !html {
        return None;
    }
    let at = resp.url().clone();
    let mut body = Vec::new();
    while body.len() < PAGE_PEEK
        && let Ok(Some(chunk)) = cancellable(cancel, async { Ok(resp.chunk().await?) }).await
    {
        body.extend_from_slice(&chunk);
    }
    body.truncate(PAGE_PEEK);
    Some((String::from_utf8_lossy(&body).into_owned(), at))
}

/// The page the Referer among `headers` names.
fn referer_of(headers: &HeaderMap) -> Option<Url> {
    header_str(headers, header::REFERER).and_then(|r| Url::parse(r).ok())
}

/// The web pages a download's file may be given on again (`sites::origin`): the browser's tab
/// it was started from (`Options::page`), then its Referer, whole though it is sent cut.
fn pages_of(opts: &Options, headers: &HeaderMap) -> Vec<Url> {
    let referer = opts.referer_page.clone().or_else(|| referer_of(headers));
    let mut pages: Vec<Url> = opts.page.iter().cloned().collect();
    // The browser's tab is often the Referer too: one page is asked once.
    if let Some(r) = referer
        && !pages.contains(&r)
    {
        pages.push(r);
    }
    pages
}

/// How long an idle keep-alive socket is kept: shorter than most servers' keep-alive, so a
/// paused download doesn't come back to sockets the server already closed.
const POOL_IDLE: Duration = Duration::from_secs(15);

/// The client for a download of `url`; a POST download's redirects are noted in `as_get`.
fn client(
    opts: &Options,
    url: &Url,
    as_get: &AsGet,
    seen: &Arc<crate::server::ServerSeen>,
) -> Result<Client, Error> {
    client_with(opts, url, as_get, seen, true)
}

/// [`client`], following redirects (`follow`) or none at all ([`hop_client`]).
fn client_with(
    opts: &Options,
    url: &Url,
    as_get: &AsGet,
    seen: &Arc<crate::server::ServerSeen>,
    follow: bool,
) -> Result<Client, Error> {
    let port = url.port_or_known_default().unwrap_or(443);
    let route = &opts.route;
    // An IP address in the URL never reaches the resolver, which drops what the chosen adapter
    // can't reach (#35): check it here.
    net::check_url(route, url)?;
    let builder = reqwest::Client::builder();
    // With an adapter chosen, the system's proxy is looked up now, so that it can be checked
    // (and a proxy on this computer recognised) like the others.
    let system = match (&opts.proxy, route.is_any()) {
        (Proxy::System, false) => Some(net::system_proxy(url)),
        _ => None,
    };
    // The proxy that carries every request of this client, when it's on this computer: such a
    // connection isn't bound; where the proxy sends the traffic is up to it.
    let mut through_local_proxy = false;
    let mut check_proxy = |proxy: &str, covers_all: bool| -> Result<(), Error> {
        let host = Url::parse(proxy)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        if net::is_this_computer(&host) {
            through_local_proxy |= covers_all;
        } else if let Ok(ip) = host.trim_matches(['[', ']']).parse() {
            route.check(ip)?;
        }
        Ok(())
    };
    // Whether a proxy carries this download (#140: the address that answers is then the
    // proxy's): known here for each kind of setting.
    let mut proxied = false;
    let builder = match (&opts.proxy, system) {
        (Proxy::None | Proxy::Direct, _) => builder.no_proxy(),
        (Proxy::System, Some(Some(proxy))) => {
            check_proxy(&proxy, true)?;
            proxied = true;
            builder.no_proxy().proxy(reqwest::Proxy::all(&proxy)?)
        }
        (Proxy::System, Some(None)) => builder.no_proxy(),
        (Proxy::System, None) => {
            proxied = net::system_proxy(url).is_some();
            net::with_system_proxy(builder)
        }
        (
            Proxy::Manual {
                url: proxy,
                login,
                http,
                https,
            },
            _,
        ) => {
            let with_login = |p: reqwest::Proxy| match login {
                Some((user, pass)) => p.basic_auth(user, pass),
                None => p,
            };
            if *http || *https {
                check_proxy(proxy, *http && *https)?;
            }
            proxied = if url.scheme() == "https" {
                *https
            } else {
                *http
            };
            let mut b = builder.no_proxy();
            if *http {
                b = b.proxy(with_login(reqwest::Proxy::http(proxy.as_str())?));
            }
            if *https {
                b = b.proxy(with_login(reqwest::Proxy::https(proxy.as_str())?));
            }
            b
        }
        // The script's first route MDM can use: a proxy, or straight to the server.
        (Proxy::Pac { script }, _) => {
            let first = crate::pac::routes(script, url).ok().and_then(|routes| {
                routes.into_iter().find_map(|r| match r {
                    crate::pac::Route::Direct => Some(None),
                    crate::pac::Route::Proxy(p) => reqwest::Proxy::all(&p).ok().map(|_| Some(p)),
                })
            });
            // No usable answer: the system's proxy, as reqwest reads it (with an adapter
            // chosen, looked up now to be checked).
            let first = match first {
                None if !route.is_any() => Some(net::system_proxy(url)),
                other => other,
            };
            match first {
                Some(Some(p)) => {
                    check_proxy(&p, true)?;
                    proxied = true;
                    builder.no_proxy().proxy(reqwest::Proxy::all(&p)?)
                }
                Some(None) => builder.no_proxy(),
                None => {
                    proxied = net::system_proxy(url).is_some();
                    net::with_system_proxy(builder)
                }
            }
        }
    };
    // A connection to this computer isn't bound (#35); its redirects may then only lead back
    // to this computer, or they would leave unbound.
    let to_this_computer = through_local_proxy
        || (net::is_this_computer(url.host_str().unwrap_or_default())
            && !matches!(opts.proxy, Proxy::Manual { .. } | Proxy::Pac { .. }));
    let ports = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Some(h) = url.host_str() {
        crate::tls::HostPort::record(&mut ports.lock().unwrap(), h, port);
    }
    let seen_cert = seen.clone();
    let builder = crate::tls::configure_site(
        builder,
        &opts.extra_roots,
        &opts.allowed_certs,
        ports.clone(),
        port,
        Arc::new(move |info| seen_cert.record_refused_cert(info)),
    );
    let builder = net::bind_route(builder, route, to_this_computer)?;
    let inner = match opts.post {
        Some(_) => as_get.policy(opts.rule_headers.clone()),
        None => get_policy(opts.rule_headers.clone()),
    };
    // The download's cookie jar (#1540) answers every request that carries no Cookie of its
    // own (each one `build` makes, each redirect) and keeps what each answer sets; it hears of
    // every address a redirect left, for its rule that nothing goes from https down to http.
    let (builder, inner) = match opts.cookie_jar.clone() {
        Some(jar) => {
            let builder = builder.cookie_provider(jar.clone());
            let policy = reqwest::redirect::Policy::custom(move |attempt| {
                for at in attempt.previous() {
                    jar.note(at);
                }
                inner.redirect(attempt)
            });
            (builder, policy)
        }
        None => (builder, inner),
    };
    let builder = if !follow {
        builder.redirect(reqwest::redirect::Policy::none())
    } else if route.is_any() {
        builder.redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if let Some(h) = attempt.url().host_str() {
                let p = attempt.url().port_or_known_default().unwrap_or(443);
                crate::tls::HostPort::record(&mut ports.lock().unwrap(), h, p);
            }
            inner.redirect(attempt)
        }))
    } else {
        let route = route.clone();
        let stay_here = to_this_computer && !through_local_proxy;
        builder.redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if let Some(h) = attempt.url().host_str() {
                let p = attempt.url().port_or_known_default().unwrap_or(443);
                crate::tls::HostPort::record(&mut ports.lock().unwrap(), h, p);
            }
            let refused = net::check_url(&route, attempt.url()).err().or_else(|| {
                (stay_here && !net::is_this_computer(attempt.url().host_str().unwrap_or(""))).then(
                    || net::NetError::Unbound {
                        label: route.label().unwrap_or_default().to_owned(),
                    },
                )
            });
            match refused {
                Some(e) => attempt.error(e),
                None => inner.redirect(attempt),
            }
        }))
    };
    seen.set_proxied(proxied);
    let http = builder
        // Keep any Referer the download carries instead of replacing it with the redirecting URL (#2110).
        .referer(false)
        // Each connection's opening timed (#140): the download's own, no extra probe.
        .connector_layer(crate::server::Timed(seen.clone()))
        .dns_resolver(Arc::new(
            dns::Resolver::new(
                &opts.hosts,
                port,
                &opts.dns,
                &opts.extra_roots,
                route,
                Some(opts.connect_timeout),
            )
            .kept_to(&opts.family),
        ))
        .http1_only()
        // Its bytes, as `header_value` takes them.
        .user_agent(opts.user_agent.as_bytes())
        .connect_timeout(opts.connect_timeout)
        .read_timeout(opts.read_timeout)
        .pool_max_idle_per_host(opts.connections() as usize)
        .pool_idle_timeout(POOL_IDLE)
        .tcp_nodelay(true)
        .build()?;
    Ok(Client {
        http,
        rules: opts.rule_headers.clone(),
        as_get: opts.post.as_ref().map(|_| as_get.clone()),
    })
}

/// Runs a download body and records its final state.
async fn run(
    body: impl Future<Output = Result<Outcome, Error>>,
    rules: Option<RuleHeaders>,
    shared: Arc<Shared>,
) -> Result<Outcome, Error> {
    let result = body.await.map_err(|e| {
        shared
            .seen
            .get()
            .map_or(e.clone(), |seen| enrich_cert(e, seen))
    });
    // Said as it stopped (`Shared::stopping`) when it was downloading.
    let said = shared.view.lock().unwrap().state == State::Stopping;
    // Refused, every way tried, without what a site rule kept back: told as that, with the rule's
    // box. A bot check stays one (`RuleHeaders::answered`: the box needn't help there, and the app
    // rests the site), unless the browser-like connection got past it and met the sign-in's.
    let kept_back = rules.as_ref().is_some_and(RuleHeaders::kept_back);
    let result = match result {
        Err(Error::Status(s)) if kept_back && matches!(s.as_u16(), 401 | 403) => {
            Err(Error::RuleKeptBack(s))
        }
        Err(Error::BotCheck) if kept_back => Err(Error::RuleKeptBack(StatusCode::FORBIDDEN)),
        other => other,
    };
    match &result {
        Ok(o) => shared.event(format!("Complete: {}", o.path.display())),
        Err(Error::Cancelled) if said => {}
        Err(Error::Cancelled) => shared.event("Stopped"),
        Err(e) => shared.event(format!("Failed: {e}")),
    }
    // The body has let go of its place and its part file: whatever waits for them goes on.
    drop(shared.settle.lock().unwrap().take());
    let mut v = shared.view.lock().unwrap();
    v.state = match &result {
        Ok(o) => {
            // Where it really is: `finish` numbers the name when another file took it meanwhile,
            // and whoever reads the view (the app's row) goes by this.
            v.file = Some(o.path.clone());
            State::Done
        }
        Err(Error::Cancelled) => State::Cancelled,
        Err(e) => {
            v.error = Some(e.to_string());
            v.failure = Some(e.clone());
            State::Failed
        }
    };
    drop(v);
    result
}

/// Before a download starts at its place (`Destination::File`): the run stopped there just
/// before has let go of it, its last bytes and its resume state written (#1328: it said it was
/// stopped as its connections closed, and a slow disk may still be writing). Waits on a thread
/// that may wait, unless the download is cancelled meanwhile; at once when nothing settles there.
/// Whether it waited.
async fn after_settling(dest: &Destination, cancel: &CancellationToken) -> Result<bool, Error> {
    let Destination::File(place) = dest else {
        return Ok(false);
    };
    if !naming::is_settling(place) {
        return Ok(false);
    }
    let place = place.clone();
    let wait = tokio::task::spawn_blocking(move || naming::wait_settled(&place));
    tokio::select! {
        _ = cancel.cancelled() => Err(Error::Cancelled),
        _ = wait => Ok(true),
    }
}

/// Before a download looks at its folder: the deletes of old files there that it must come
/// after ([`naming::clear`]: a Redownload's, a duplicate overwritten, a restart under the same
/// name) have finished, on a thread that may wait (the disk can take seconds), unless the
/// download is cancelled meanwhile. Nothing being deleted there: at once.
async fn after_clearing(dir: &Path, cancel: &CancellationToken) -> Result<(), Error> {
    if !naming::being_cleared(dir) {
        return Ok(());
    }
    let dir = dir.to_owned();
    let wait = tokio::task::spawn_blocking(move || naming::wait_cleared(&dir));
    tokio::select! {
        _ = cancel.cancelled() => Err(Error::Cancelled),
        _ = wait => Ok(()),
    }
}

async fn run_fresh(
    req: Request,
    opts: Options,
    shared: Arc<Shared>,
    cancel: CancellationToken,
    kept: Option<KeptAnswer>,
) -> Result<Outcome, Error> {
    // The cookie jar of the look whose answer it goes on with (#1540), else its own.
    let mut opts = match kept.as_ref().and_then(|k| k.jar.clone()) {
        Some(jar) => Options {
            cookie_jar: Some(jar),
            ..opts
        },
        None => opts.with_jar(),
    };
    // The first request had to give up the browser's User-Agent (#372).
    let mut asked_as_mdm = false;
    // It went under MDM's own name, the only one the site's bot check let through (#1422).
    let mut asked_own = false;
    // The answer came from where the browser's download ended (`Target::at_browser_final`).
    let mut at_browser_final = false;
    shared.limiter.set(opts.speed_limit);
    let (shared, cancel) = (&shared, &cancel);
    shared.conn(0, |_| {});
    // Probe on connection 0: a plain GET (or the form's POST) whose body becomes the segment
    // starting at 0; or the look's answer kept for it (#28), not asked for again.
    // A web page where the download expects another kind of file is an error (#533): the look's
    // answer, asked before the file's name was settled, is asked for again then (`get` says so).
    let expects = expects_other_file(
        opts.expected_type.as_deref(),
        opts.expected_size,
        dest_name(&req.dest),
        &req.url,
    );
    let kept = kept.filter(|k| {
        k.url == req.url
            && k.at.elapsed() < KEEP_ANSWER_FOR
            && !(expects && is_web_page(&k.head.headers) && !named(&k.head.headers))
    });
    let mut unlocked = kept.as_ref().and_then(|k| k.unlocked.clone());
    // Where the first request went: a service's (or a helper's, #769) direct link when one gave
    // it, which isn't a redirect.
    let mut first_at = req.url.clone();
    // The browser-like connection the download goes on with, when only it got through (#668).
    let mut browser: Option<Arc<crate::browserlike::Browser>> = None;
    let (as_get, client0, (head, body), headers, ttfb) = match kept {
        Some(k) => {
            shared.event(
                "Connection 1: continuing from the answer the file's information window got",
            );
            let _ = shared.seen.set(k.seen);
            if let Some(switch) = k.family {
                switch.keep(&mut opts);
                shared.event(switch.said());
            }
            browser = k.browser;
            at_browser_final = k.at_browser_final;
            // The look got through under MDM's own name (#1422): so does the rest.
            if let Some(own) = k.own_agent {
                opts = speaking_own(&opts, own);
                asked_own = true;
            }
            (k.as_get, k.client, (k.head, k.body), k.headers, k.took)
        }
        None => 'first: {
            // Through a service account (#44): its direct link, without the host's cookies
            // or logins. The host's link stays the download's origin, asked again (through the
            // service) when the direct link dies.
            unlocked = unlock_origin(&opts, &req.url, Some(shared), cancel).await?;
            let (target, mut asked) = match &unlocked {
                Some(u) => (u.url.clone(), u.headers.clone()),
                None => (req.url.clone(), req.headers.clone()),
            };
            // A server that slows long answers down (`request_cap`): the first request is a
            // range of that size too, its total the file's size.
            if let Some(cap) = opts.cap() {
                asked.insert(header::RANGE, range_value(0, cap));
            }
            first_at = target.clone();
            let as_get = AsGet::default();
            let seen = shared.seen.get_or_init(Default::default).clone();
            // The download's own User-Agent, which the browser-like connection carries (#668),
            // even when MDM's connection had to give it up (#372, #1422).
            let given_agent = (opts.user_agent.clone(), opts.automatic_agent);
            // #1422: a site whose bot check let only MDM's own name through earlier this
            // session is asked so at once, not refused twice more first.
            let own = own_agent(&opts, &asked).filter(|_| unlocked.is_none());
            // The options as given, while the remembered name stands in for theirs.
            let mut given = None;
            if let Some(own) = own.clone().filter(|_| crate::agent::own_for(&target)) {
                shared.event(format!(
                    "{}: answered Mister Download Manager under its own name earlier; asking so",
                    target.host_str().unwrap_or("?"),
                ));
                given = Some(opts.clone());
                opts = speaking_own(&opts, own);
                asked_own = true;
            }
            // Its own name tried already: not once more after the browser-like connection.
            let own_tried = asked_own;
            let mut as_given = opts.clone();
            let ask = FirstAsk {
                given: given.as_ref(),
                as_get: &as_get,
                seen: &seen,
                expects,
                unlocked: unlocked.is_some(),
                shared,
                cancel,
            };
            // #1778: a site rule asks the way a browser connects from the first request.
            if unlocked.is_none()
                && let Some((b, answer, switch)) =
                    browser_at_once(&opts, &target, &asked, expects, |e| shared.event(e), cancel)
                        .await?
            {
                if let Some(switch) = switch {
                    switch.keep(&mut opts);
                }
                browser = Some(b);
                let (head, body, headers, ttfb) = answer;
                let client0 = client(&opts, &target, &as_get, &seen)?;
                break 'first (as_get, client0, (head, body), headers, ttfb);
            }
            let (mut client0, first_raw, as_mdm) = ask.at(&mut opts, &target, &asked).await?;
            asked_as_mdm = as_mdm;
            // Convert `Response` to `(Head, Body)` and run #3829's short-refusal check before
            // #2730 (`sites::expiring`) and #630 (`opts.browser_final`) fallbacks so a one-time
            // refusal falls through `link_refused(&e)`.
            let mut first: Result<((Head, Body, HeaderMap), Duration), Error> = match first_raw {
                Ok(((resp, headers), ttfb)) => {
                    let head = Head::of(&resp);
                    let mut body = Body::Http(resp);
                    let check_name = dest_name(&req.dest).map_or_else(
                        || {
                            naming::file_name(
                                named(&head.headers).then_some("").or(None),
                                &head.url,
                            )
                        },
                        str::to_owned,
                    );
                    if head.status.is_success() {
                        match not_short_text_for_binary(
                            body,
                            &head.headers,
                            head.len,
                            opts.expected_type.as_deref(),
                            opts.expected_size,
                            &check_name,
                            cancel,
                        )
                        .await
                        {
                            Ok(b) => {
                                body = b;
                                Ok(((head, body, headers), ttfb))
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(((head, body, headers), ttfb))
                    }
                }
                Err(e) => Err(e),
            };
            // The remembered name was given up (`OwnName::given`): nothing below asks under it.
            if asked_own && own.as_deref() != Some(opts.user_agent.as_str()) {
                asked_own = false;
                as_given = opts.clone();
            }
            // #2730: a site's address that expired before the download started (it waited in a
            // queue): the page that gives a fresh one is asked at once.
            if let Err(e) = &first
                && link_refused(e)
                && unlocked.is_none()
                && opts.post.is_none()
                && sites::expiring(&target)
                && let pages = pages_of(&opts, &opts.headers_at(&target, &asked))
                && let Some((page, headers)) = origin_of(&target, &asked, &target, false, &pages)
            {
                shared.event(format!(
                    "{}: {e}; asking the page it came from for a fresh address ({})",
                    target.host_str().unwrap_or("?"),
                    page.host_str().unwrap_or("?"),
                ));
                let mut again = as_given.clone();
                match ask.at(&mut again, &page, &headers).await {
                    Ok((client1, Ok(((resp, h), ttfb)), as_mdm)) => {
                        let head = Head::of(&resp);
                        (opts, client0, first, asked_as_mdm) = (
                            again,
                            client1,
                            Ok(((head, Body::Http(resp), h), ttfb)),
                            as_mdm,
                        );
                    }
                    Ok((_, Err(Error::Cancelled), _)) | Err(Error::Cancelled) => {
                        return Err(Error::Cancelled);
                    }
                    Ok((_, Err(e), _)) | Err(e) => {
                        shared.event(format!("{}: {e}", page.host_str().unwrap_or("?")));
                    }
                }
            }
            // #630: the link refused, where the browser's own download of it ended is asked
            // once, as the link was (the browser's User-Agent first). The link's refusal is
            // the one told if that fails too.
            if let Err(e) = &first
                && link_refused(e)
                && unlocked.is_none()
                && let Some(other) = opts
                    .browser_final
                    .clone()
                    .filter(|o| *o != target && supported(o) && !crate::ftp::is_ftp(o))
            {
                shared.event(format!(
                    "{}: {e}; asking where the browser's download ended ({})",
                    target.host_str().unwrap_or("?"),
                    other.host_str().unwrap_or("?"),
                ));
                // A form's (#2461): the browser reached its file there with a GET (a
                // Post/Redirect/Get), so it is asked so, without the form's body or its headers;
                // the rest of the download asks that address with GET too (`as_get`).
                let mut again = as_given.clone();
                let mut headers = headers_at_end(&asked, &target, &other);
                post_for(&again, true, &mut headers);
                again.post = None;
                match ask.at(&mut again, &other, &headers).await {
                    Ok((client1, Ok(((resp, h), ttfb)), as_mdm)) => {
                        let head = Head::of(&resp);
                        if as_given.post.is_some() {
                            as_get.0.lock().unwrap().insert(head.url.clone());
                            again.post = as_given.post.clone();
                        }
                        at_browser_final = true;
                        (opts, client0, first, asked_as_mdm) = (
                            again,
                            client1,
                            Ok(((head, Body::Http(resp), h), ttfb)),
                            as_mdm,
                        );
                    }
                    Ok((_, Err(Error::Cancelled), _)) | Err(Error::Cancelled) => {
                        return Err(Error::Cancelled);
                    }
                    Ok((_, Err(e), _)) | Err(e) => {
                        shared.event(format!("{}: {e}", other.host_str().unwrap_or("?")));
                    }
                }
            }
            // A media/subresource server (e.g. a video CDN) may refuse a request with 403 when
            // browser `Sec-Fetch-*` headers are absent; retry once with `Sec-Fetch-Site` derived
            // from the page/Referer and `Sec-Fetch-Mode: no-cors` / `Sec-Fetch-Dest: video`.
            if matches!(first, Err(Error::Status(StatusCode::FORBIDDEN)))
                && unlocked.is_none()
                && opts.post.is_none()
                && let carried = opts.headers_at(&target, &asked)
                && !carried.contains_key("sec-fetch-dest")
                && (carried.contains_key(header::REFERER) || opts.page.is_some())
            {
                let mut with_fetch = asked.clone();
                for (name, value) in &with_media_sec_fetch(&carried, opts.page.as_ref(), &target) {
                    if name.as_str().starts_with("sec-fetch-") {
                        with_fetch.insert(name, value.clone());
                    }
                }
                let mut again = as_given.clone();
                match ask.at(&mut again, &target, &with_fetch).await {
                    Ok((client1, Ok(((resp, h), ttfb)), as_mdm)) => {
                        let head = Head::of(&resp);
                        (opts, client0, first, asked_as_mdm) = (
                            again,
                            client1,
                            Ok(((head, Body::Http(resp), h), ttfb)),
                            as_mdm,
                        );
                    }
                    Ok((_, Err(Error::Cancelled), _)) | Err(Error::Cancelled) => {
                        return Err(Error::Cancelled);
                    }
                    Ok((_, Err(_), _)) | Err(_) => {
                        if crate::browserlike::AVAILABLE {
                            let mut b_opts = as_given.clone();
                            match browser_ask(&b_opts, &target, &with_fetch, expects, cancel).await
                            {
                                Ok((b, (head, body, headers, ttfb), switch)) => {
                                    if let Some(switch) = switch {
                                        switch.keep(&mut b_opts);
                                    }
                                    opts = b_opts;
                                    browser = Some(b);
                                    let client0 = client(&opts, &target, &as_get, &seen)?;
                                    break 'first (as_get, client0, (head, body), headers, ttfb);
                                }
                                Err(Error::Cancelled) => return Err(Error::Cancelled),
                                Err(e @ Error::Adapter(_)) => return Err(e),
                                Err(_) => {}
                            }
                        }
                    }
                }
            }
            // #2996: a server that serves its file only in bounded pieces (Bilibili's Akamai
            // mirrors refuse a request without a Range, an open one, or one past some size, with
            // their edge's 403 page) is asked once more for the first piece; a 206 says so, and
            // the whole download goes on in pieces of that size (`request_cap`).
            if let Err(e) = &first
                && in_pieces_may_help(e, &opts, &asked, unlocked.is_some())
            {
                let host = target.host_str().unwrap_or("?").to_owned();
                shared.event(format!(
                    "{host}: {e}; asking for its first {} only",
                    disk::human(PIECE_CAP)
                ));
                let mut again = opts.clone();
                let mut ranged = asked.clone();
                ranged.insert(header::RANGE, range_value(0, PIECE_CAP));
                match ask.at(&mut again, &target, &ranged).await {
                    Ok((client1, Ok(((resp, h), ttfb)), as_mdm))
                        if resp.status() == StatusCode::PARTIAL_CONTENT =>
                    {
                        shared.event(format!(
                            "{host} serves the file in pieces only: downloading it in pieces of {}",
                            disk::human(PIECE_CAP)
                        ));
                        again.request_cap = Some(PIECE_CAP);
                        let head = Head::of(&resp);
                        (opts, client0, first, asked_as_mdm) = (
                            again,
                            client1,
                            Ok(((head, Body::Http(resp), h), ttfb)),
                            as_mdm,
                        );
                    }
                    Ok((_, Err(Error::Cancelled), _)) | Err(Error::Cancelled) => {
                        return Err(Error::Cancelled);
                    }
                    Err(e @ Error::Adapter(_)) => return Err(e),
                    // Not that: the first refusal stays the one handled below.
                    Ok((_, Ok(_), _)) => shared.event(format!("{host}: not in pieces either")),
                    Ok((_, Err(e), _)) | Err(e) => shared.event(format!("{host}: {e}")),
                }
            }
            // #3470: cut off as a browser, answered under MDM's own name (`OwnName`).
            asked_own |= own.as_deref() == Some(opts.user_agent.as_str());
            // #668: the site refused MDM's connection as a program's (its bot check, or a 412):
            // asked once more, the way a browser connects, at the same address with the same
            // headers. Its refusal stays the one told if that fails too.
            match first {
                Ok(((head, body, headers), ttfb)) => (as_get, client0, (head, body), headers, ttfb),
                Err(e) if refused_as_a_program(&e) && unlocked.is_none() && opts.post.is_none() => {
                    if asked_as_mdm || asked_own {
                        (opts.user_agent, opts.automatic_agent) = given_agent;
                        (asked_as_mdm, asked_own) = (false, false);
                    }
                    if own_tried {
                        // Remembered, but no longer let through: learnt again next time.
                        crate::agent::forget_own(&target);
                    }
                    match browser_first(&opts, &target, &asked, e, expects, shared, cancel).await {
                        Ok((b, head, body, headers, ttfb, switch)) => {
                            // #1660: the rest of the download keeps to the family it took.
                            if let Some(switch) = switch {
                                switch.keep(&mut opts);
                            }
                            browser = Some(b);
                            (as_get, client0, (head, body), headers, ttfb)
                        }
                        // #1422: refused the way a browser connects too; once more under MDM's
                        // own name, the last try.
                        Err(refused) if refused_as_a_program(&refused) && !own_tried => {
                            let Some(own) = own else {
                                return Err(refused);
                            };
                            let (o, client1, ((resp, headers), ttfb)) =
                                ask.as_own(&opts, own, &target, &asked, refused).await?;
                            (opts, asked_own) = (o, true);
                            let head = Head::of(&resp);
                            (as_get, client1, (head, Body::Http(resp)), headers, ttfb)
                        }
                        Err(e) => return Err(enrich_cert(e, &seen)),
                    }
                }
                Err(e) => return Err(enrich_cert(e, &seen)),
            }
        }
    };
    if at_browser_final {
        opts.referer_page = referer_of(&req.headers);
    }
    // The probe's answer is here: its body's pace counts from now (`Ctx::probe_answered`).
    let probe_answered = std::time::Instant::now();
    // Whichever connection it came through, the browser-like one too (#954); the look's answer,
    // kept, was told as it came.
    shared.seen.get_or_init(Default::default).answered(&head);
    if let Some(rules) = &opts.rule_headers
        && head.status.is_success()
    {
        rules.let_through();
    }
    // The browser-like connection (#668) downloads on as many connections as any download: the
    // first part asked of it tells whether the site takes ranges on it (`wait_for_ranges`,
    // `request`), else it goes on with this one connection, as a browser downloads.
    // The service's own cap on connections to its link (Real-Debrid's "chunks").
    if let Some(cap) = unlocked
        .as_ref()
        .and_then(|u| u.max_connections)
        .filter(|c| *c >= 1)
    {
        opts.max_connections = opts.max_connections.min(cap);
    }
    let preempt_after = (ttfb * PREEMPT_TTFB).max(PREEMPT_MIN);
    let size = match head.status {
        StatusCode::OK => head.len,
        // Some servers answer partially even without Range; accept it if it starts at 0.
        StatusCode::PARTIAL_CONTENT => match parse_content_range(&head.headers)? {
            (0, _, total) => total,
            (start, ..) => return Err(Error::BadRange(format!("probe started at {start}"))),
        },
        s => return Err(Error::Status(s)),
    };
    let ranges = if head.status == StatusCode::PARTIAL_CONTENT {
        RANGES_YES
    } else {
        RANGES_UNKNOWN
    };
    // The first answer says the server takes ranges (`Accept-Ranges: bytes`).
    let advertised = ranges == RANGES_YES
        || header_str(&head.headers, header::ACCEPT_RANGES)
            .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("bytes")));
    let final_url = head.url.clone();
    shared.event(format!(
        "Connected to {}{}: {}, size {}",
        final_url.host_str().unwrap_or("?"),
        if final_url != first_at {
            " (redirected)"
        } else {
            ""
        },
        head.status,
        size.map_or("unknown".to_owned(), disk::human),
    ));
    // #1460: no larger than a page where the browser's file is larger than any, however it was
    // asked (the look's kept answer, the browser-like connection, MDM's own name).
    if let Some(sent) = size {
        not_the_file(opts.expected_size, sent)?;
    }
    // Credentials stay with the host they were given for, with the cookies pages set on the way
    // (`get`); the first request's own range (`request_cap`) isn't theirs.
    let mut headers = headers;
    headers.remove(header::RANGE);
    // A POST stays one if its redirects kept it (307, 308); it is sent again only once the
    // server has answered a range (206): `Accept-Ranges` alone isn't proof, and a form may do
    // something each time it is posted (an export, an order).
    let post = post_for(&opts, as_get.contains(&final_url), &mut headers);
    // So is a download on the browser-like connection (#668): one connection asks for a part
    // first, and the others follow its 206; a site that takes the whole file on it but refuses
    // its ranges (or ignores them) leaves it on one connection (`request`).
    let wait_for_ranges = (post.is_some() || browser.is_some()) && ranges != RANGES_YES;
    let h = &head.headers;
    // The expected hash: the user's, else what a full (200) answer announces for its content
    // (the server's, which only warns, and none when the answer says its body was transformed).
    let checksum = opts.checksum.clone().or_else(|| {
        (head.status == StatusCode::OK)
            .then(|| crate::verify::Hash::from_headers(h))
            .flatten()
    });
    let validators = Validators {
        digests: digests_of(h),
        ..Validators::from_response(
            header_str(h, header::ETAG),
            header_str(h, header::LAST_MODIFIED),
            header_str(h, header::DATE),
            final_url.host_str(),
        )
    };
    // The server's date for the finished file (Options::server_time): its Last-Modified as
    // sent, whether or not it is strong enough to resume by.
    let stamp = opts
        .server_time
        .then(|| header_str(h, header::LAST_MODIFIED))
        .flatten()
        .and_then(|lm| httpdate::parse_http_date(lm).ok());

    let content_type = head
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    // #701: a page where a kind of file that never is one was expected, whatever type it came
    // as (application/octet-stream, none, or text/html under a file's name of the server's): its
    // first bytes say so, before anything is saved. The name is the one it would be saved as.
    let expected_name = dest_name(&req.dest).map_or_else(
        || name_for(&head, None, unlocked.as_ref(), &opts),
        str::to_owned,
    );
    let never_page = never_a_page(opts.expected_type.as_deref(), &expected_name);
    let body = if never_page {
        not_a_page(body, cancel).await?
    } else {
        body
    };
    // #1460: an answer that doesn't say its size, read as far as a page goes first where the
    // browser's file is larger: one that ends there isn't the file.
    let body = match size {
        None => not_short(body, opts.expected_size, cancel).await?,
        Some(_) => body,
    };
    // #3829: a short text refusal (200 OK) in place of a binary format with a known signature
    // (e.g. a one-time `.xlsx` export returning "Access denied"), regardless of Content-Type.
    let body = not_short_text_for_binary(
        body,
        &head.headers,
        size,
        opts.expected_type.as_deref(),
        opts.expected_size,
        &expected_name,
        cancel,
    )
    .await?;
    // A file the engine names whose address and server leave its type unsaid: its first bytes
    // say it (#800), and still come first to the file.
    let (body, sniffed) =
        if matches!(req.dest, Destination::Dir(_)) && names_by_bytes(&head, unlocked.as_ref()) {
            sniff_body(body, cancel).await?
        } else {
            (body, None)
        };
    let (dest, _held, file) = open_destination(&req.dest, size, &opts, || {
        name_for(&head, sniffed, unlocked.as_ref(), &opts)
    })
    .await?;
    downloading(shared, &dest, size, ranges);
    // #2643: an answer compressed for the way is uncompressed once every byte is in.
    take_coding(shared, &head.headers, &dest, size);
    let file = Arc::new(file);
    // A part (206) whose range says where it ends, its file's size unsaid (`bytes 0-N/*`): its
    // body must reach that end (#2222).
    let range_len = (head.status == StatusCode::PARTIAL_CONTENT)
        .then(|| parse_content_range(&head.headers).ok())
        .flatten()
        .map(|(start, end, _)| end.saturating_sub(start) + 1);
    let mut size_unchecked = false;

    let size = if let Some(size) = size {
        let mut planner = Planner::new(size, opts.min_split);
        planner.set_preempt_after(preempt_after);
        planner.set_sequential(shared.sequential.load(Ordering::Relaxed));
        *shared.planner.lock().unwrap() = Some(planner);
        let mut saved = ResumeState::new(
            req.url.clone(),
            final_url.clone(),
            dest.clone(),
            size,
            validators.clone(),
        );
        saved.content_type = content_type.clone();
        saved.content_encoding = content_encoding(&head.headers);
        saved.checksum = checksum.clone();
        saved.final_get = opts.post.is_some() && post.is_none();
        saved.asked_as_mdm = asked_as_mdm;
        saved.asked_as_own = asked_own;
        saved.browser_like = browser.is_some();
        saved.at_browser_final = at_browser_final;
        saved.ipv4 = final_url.host_str().and_then(|h| opts.family_of(h));
        saved.request_cap = opts.cap();
        saved.came_over_https = opts.came_over_https();
        let ctx = Arc::new(Ctx {
            client: client0.clone(),
            validators: Mutex::new(validators),
            target: Mutex::new(Target {
                url: final_url.clone(),
                headers: headers.clone(),
                post: post.clone(),
                generation: 0,
                mirror: None,
                at_browser_final,
            }),
            origin: origin_of(
                &req.url,
                &req.headers,
                &final_url,
                browser.is_some(),
                &pages_of(&opts, &opts.headers_at(&req.url, &req.headers)),
            ),
            refreshed: Default::default(),
            answered: Default::default(),
            asking: Default::default(),
            asked: Default::default(),
            size,
            file: file.clone(),
            opts: opts.clone(),
            shared: shared.clone(),
            // A child token: the supervisor stops its own connections without cancelling the
            // download (which may still fall back to one connection).
            cancel: cancel.child_token(),
            stop: cancel.clone(),
            ranges: AtomicU8::new(ranges),
            advertised,
            wait_for_ranges,
            range_answered: Default::default(),
            digest_learned: Default::default(),
            vetting: Default::default(),
            vouched: Mutex::new(Vouched::new(saved.bytes_from.clone(), true)),
            comparing: Default::default(),
            compared: Default::default(),
            as_get,
            web_page_ok: expects_web_page(&dest, content_type.as_deref()),
            never_page,
            ftp: None,
            browser: browser.clone(),
            answer_time_unknown: AtomicBool::new(false),
            probe_answered: Some(probe_answered),
        });
        match segmented(ctx, saved, Some(body)).await {
            Ok(()) => size,
            // The server ignores ranges and the probe's data can't be kept: start over on
            // one connection.
            Err(Error::NoRanges) => {
                *shared.planner.lock().unwrap() = None;
                shared.view.lock().unwrap().resumable = Some(false);
                let (head_len, resp_headers, body) = match &browser {
                    Some(b) => {
                        let (head, body, _) = b.get(final_url, headers, false, cancel).await?;
                        crate::browserlike::check_first(&head, expects)?;
                        (head.len, head.headers, body)
                    }
                    None => {
                        let agent = opts.site_agent();
                        let (resp, ..) = get(
                            &client0,
                            final_url,
                            headers,
                            post.as_ref(),
                            agent,
                            expects,
                            opts.cookie_jar.as_deref(),
                            cancel,
                        )
                        .await?;
                        (
                            resp.content_length(),
                            resp.headers().clone(),
                            Body::Http(resp),
                        )
                    }
                };
                if let Some(sent) = head_len {
                    not_the_file(opts.expected_size, sent)?;
                }
                let body = if never_page {
                    not_a_page(body, cancel).await?
                } else {
                    body
                };
                let body = match head_len {
                    None => not_short(body, opts.expected_size, cancel).await?,
                    Some(_) => body,
                };
                let body = not_short_text_for_binary(
                    body,
                    &resp_headers,
                    head_len,
                    opts.expected_type.as_deref(),
                    opts.expected_size,
                    &expected_name,
                    cancel,
                )
                .await?;
                single_stream(body, &file, shared, opts.global.as_deref(), cancel).await?
            }
            Err(e) => return Err(e),
        }
    } else {
        let got = single_stream(body, &file, shared, opts.global.as_deref(), cancel).await?;
        // #2222: an answer without a length ends the same way whether the file ended there or
        // its connection was cut (a clean close, a last chunk): it is never taken as whole
        // where something says it isn't. What arrived when the user stopped an endless stream
        // and kept it (#1780) is the file as they chose it.
        let kept = shared.kept.load(Ordering::Relaxed);
        if let Some(want) = range_len.filter(|n| *n != got && !kept) {
            shared.event(format!(
                "The server's answer ended at {} of the {} its range said: it was cut short",
                disk::human(got),
                disk::human(want)
            ));
            return Err(Error::ShortBody);
        }
        if !kept {
            size_unchecked = !check_end(
                got,
                &head.headers,
                &final_url,
                &headers,
                post.as_ref(),
                &client0,
                browser.as_deref(),
                &opts,
                shared,
                cancel,
            )
            .await?;
        }
        got
    };
    verify_part(shared, &dest, checksum.as_ref()).await?;
    let (file, size) = decode_part(shared, file, &dest, size, checksum.as_ref()).await?;
    let replace = replaces(&req.dest, &opts);
    let out = finish(shared, file, &dest, size, stamp, replace, opts.keep_state)?;
    Ok(Outcome {
        size_unchecked,
        ..out
    })
}

/// Prepare the destination of a new download of `size` bytes (if known), named `name()` in a
/// chosen folder: the folder exists, the file fits on the drive beside the files being written
/// there already (its [`disk::Promise`], to keep while it is written), the name is reserved in
/// this process, and the part file is created (exclusively, for a chosen folder: another program
/// may have taken the name meanwhile) at its full size, and shown to `opts.on_file_created`.
async fn open_destination(
    dest: &Destination,
    size: Option<u64>,
    opts: &Options,
    name: impl FnOnce() -> String,
) -> Result<(PathBuf, Held, File), Error> {
    // The folder must exist: we create it, but a removed drive or offline share can't be.
    let folder = dest.folder().to_owned();
    // A folder picked on a removable drive is made through its granted access (`docs`, #3243).
    crate::docs::create_dir_all(&folder)
        .map_err(|_| Error::DestinationUnavailable(folder.clone()))?;
    if let Destination::File(p) | Destination::Free(p) = dest
        && !naming::path_fits(p)
    {
        return Err(Error::PathTooLong(p.clone()));
    }
    // Will it fit, beside the files being written there already (#3228)? Refuse now rather
    // than fail half-way (a drive we can't identify is skipped). Off the async threads, and
    // bounded: a stale network drive can hang the volume probe.
    let promise = match size {
        Some(size) => disk::promise(folder, size).await?,
        None => None,
    };
    let (dest, reservation, file, lock) = match dest {
        Destination::File(p) => {
            let r = naming::reserve(p).ok_or_else(|| Error::InUse(p.clone()))?;
            let lock = state_lock_for(&state_path(p), p)?;
            let file = crate::docs::create_truncate(&naming::part_path(p))?;
            (p.clone(), r, file, lock)
        }
        Destination::Dir(dir) => {
            let name = name();
            // Shortened to fit Windows' path limit; a folder too deep for any name is an error.
            let name =
                naming::fit_name(dir, &name).ok_or_else(|| Error::PathTooLong(dir.join(&name)))?;
            claim_free(dir, &name, false)?
        }
        Destination::Free(p) => {
            let dir = p.parent().unwrap_or(Path::new(""));
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            claim_free(dir, &name, opts.replace_existing)?
        }
    };
    // Before any data: a mark the hook sets (Mark of the Web, quarantine) is on the file from
    // its first byte, and the final rename keeps it.
    if let Some(hook) = &opts.on_file_created {
        (hook.0)(&naming::part_path(&dest));
    }
    if let Some(size) = size {
        // Sparse first: writes far into a merely extended file make NTFS zero-fill up to them.
        if size >= sparse::MIN_SIZE {
            sparse::set(&file, true);
        }
        file.set_len(size)?;
    }
    if let Some(p) = &promise {
        p.part(&naming::part_path(&dest));
    }
    Ok((
        dest,
        Held {
            _name: reservation,
            _space: promise,
            _lock: lock,
        },
        file,
    ))
}

/// What a new download holds for as long as it is written: its name in this process, and its
/// share of the drive's free space (#3228).
struct Held {
    _name: naming::Reservation,
    _space: Option<disk::Promise>,
    _lock: crate::state::StateLock,
}

/// `name` in `dir`, or the next free numbered name (`naming::unique_path`; with `replace`, a file
/// there to be replaced doesn't count: `naming::replacing_path`): reserved in this process, its
/// part file created exclusively (another program may take the name meanwhile).
fn claim_free(
    dir: &Path,
    name: &str,
    replace: bool,
) -> Result<(PathBuf, naming::Reservation, File, crate::state::StateLock), Error> {
    let mut attempt = 0;
    loop {
        let dest = if replace {
            naming::replacing_path(dir, name)
        } else {
            naming::unique_path(dir, name)
        };
        if let Some(r) = naming::reserve(&dest) {
            let lock = match state_lock_for(&state_path(&dest), &dest) {
                Ok(lock) => lock,
                Err(Error::InUse(_)) if attempt < 100 => {
                    attempt += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            // Read too: reconnecting connections re-read their last bytes (overlap check).
            match crate::docs::create_new(&naming::part_path(&dest)) {
                Ok(file) => return Ok((dest, r, file, lock)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 100 => {}
                Err(e) => return Err(e.into()),
            }
        }
        attempt += 1;
    }
}

/// The download has its file and is receiving it.
fn downloading(shared: &Shared, dest: &Path, size: Option<u64>, ranges: u8) {
    let mut v = shared.view.lock().unwrap();
    v.state = State::Downloading;
    v.file = Some(dest.to_owned());
    v.size = size;
    v.resumable = (ranges == RANGES_YES)
        .then_some(true)
        .or(size.is_none().then_some(false));
}

/// A new FTP download: as `run_fresh`, with the server's `SIZE` and `MDTM` for the answer's
/// headers and `REST` for ranges.
async fn run_fresh_ftp(
    req: Request,
    opts: Options,
    shared: Arc<Shared>,
    cancel: CancellationToken,
) -> Result<Outcome, Error> {
    shared.limiter.set(opts.speed_limit);
    let (shared, cancel) = (&shared, &cancel);
    let site = Arc::new(crate::ftp::Site::new(&req.url, &req.headers, &opts)?);
    // Connection 0 asks about the file and receives it from byte 0 (the probe).
    shared.conn(0, |_| {});
    let ((facts, first), ttfb) = first_try(
        &opts,
        shared,
        cancel,
        &crate::hosts::server_of(&req.url),
        || site.start(),
    )
    .await?;
    // Its transfer is under way: the probe's pace counts from now (`Ctx::probe_answered`).
    let probe_answered = std::time::Instant::now();
    let preempt_after = (ttfb * PREEMPT_TTFB).max(PREEMPT_MIN);
    let size = facts.size;
    shared.event(format!(
        "Connected to {} ({}), size {}",
        req.url.host_str().unwrap_or("?"),
        match req.url.scheme() {
            "ftp" => "FTP",
            _ => "FTPS",
        },
        size.map_or("unknown".to_owned(), disk::human),
    ));
    let ranges = if facts.rest {
        RANGES_YES
    } else {
        RANGES_UNKNOWN
    };
    // The modification time stands in for Last-Modified: resume checks it.
    let validators = Validators {
        last_modified: facts.modified.map(httpdate::fmt_http_date),
        ..Validators::default()
    };
    let stamp = opts.server_time.then_some(facts.modified).flatten();
    let (dest, _held, file) =
        open_destination(&req.dest, size, &opts, || naming::file_name(None, &req.url)).await?;
    downloading(shared, &dest, size, ranges);
    let file = Arc::new(file);
    let first = Body::Ftp(first);
    let size = if let Some(size) = size {
        let mut planner = Planner::new(size, opts.min_split);
        planner.set_preempt_after(preempt_after);
        planner.set_sequential(shared.sequential.load(Ordering::Relaxed));
        *shared.planner.lock().unwrap() = Some(planner);
        // No password on disk: whoever resumes gives the login again.
        let url = crate::ftp::without_password(&req.url);
        let mut saved = ResumeState::new(
            url.clone(),
            url.clone(),
            dest.clone(),
            size,
            validators.clone(),
        );
        saved.checksum = opts.checksum.clone();
        let ctx = Arc::new(Ctx {
            // FTP's connections are its own (`ftp`): this client's are none of the server's.
            client: client(&opts, &req.url, &AsGet::default(), &Default::default())?,
            validators: Mutex::new(validators),
            target: Mutex::new(Target {
                url,
                headers: HeaderMap::new(),
                post: None,
                generation: 0,
                mirror: None,
                at_browser_final: false,
            }),
            origin: None,
            refreshed: Default::default(),
            answered: Default::default(),
            asking: Default::default(),
            asked: Default::default(),
            size,
            file: file.clone(),
            opts: opts.clone(),
            shared: shared.clone(),
            cancel: cancel.child_token(),
            stop: cancel.clone(),
            ranges: AtomicU8::new(ranges),
            // FTP's REST is asked for, not advertised.
            advertised: true,
            wait_for_ranges: false,
            range_answered: Default::default(),
            digest_learned: Default::default(),
            vetting: Default::default(),
            vouched: Mutex::new(Vouched::new(saved.bytes_from.clone(), true)),
            comparing: Default::default(),
            compared: Default::default(),
            as_get: AsGet::default(),
            web_page_ok: true,
            never_page: false,
            ftp: Some(site.clone()),
            browser: None,
            answer_time_unknown: AtomicBool::new(false),
            probe_answered: Some(probe_answered),
        });
        match segmented(ctx, saved, Some(first)).await {
            Ok(()) => size,
            // REST refused: the probe's data can't be kept; the whole file on one connection.
            Err(Error::NoRanges) => {
                *shared.planner.lock().unwrap() = None;
                shared.view.lock().unwrap().resumable = Some(false);
                let t = cancellable(cancel, site.open_at(0, Some(size))).await?;
                single_stream(Body::Ftp(t), &file, shared, opts.global.as_deref(), cancel).await?
            }
            Err(e) => return Err(e),
        }
    } else {
        single_stream(first, &file, shared, opts.global.as_deref(), cancel).await?
    };
    verify_part(shared, &dest, opts.checksum.as_ref()).await?;
    let replace = replaces(&req.dest, &opts);
    finish(shared, file, &dest, size, stamp, replace, opts.keep_state)
}

async fn run_resume(
    saved: ResumeState,
    state_file: PathBuf,
    headers: HeaderMap,
    opts: Options,
    shared: Arc<Shared>,
    cancel: CancellationToken,
) -> Result<Outcome, Error> {
    let diag_shared = shared.clone();
    let diag_state = state_file.clone();
    let report_dir = opts.report_dir.clone();
    shared
        .diag
        .on
        .store(report_dir.is_some(), Ordering::Relaxed);
    let result = run_resume_inner(saved, state_file, headers, opts, shared, cancel).await;
    if let (Err(Error::FileChanged), Some(dir)) = (&result, &report_dir) {
        diag_shared.write_diag(&diag_state, dir);
    }
    result
}

async fn run_resume_inner(
    saved: ResumeState,
    state_file: PathBuf,
    mut headers: HeaderMap,
    mut opts: Options,
    shared: Arc<Shared>,
    cancel: CancellationToken,
) -> Result<Outcome, Error> {
    if let Some(mode) = opts.repair.take() {
        repair_state_with_cancel(&state_file, headers.clone(), opts.clone(), mode, &cancel).await?;
        let saved = ResumeState::load(&state_file).map_err(Error::BadState)?;
        return Box::pin(run_resume_inner(
            saved, state_file, headers, opts, shared, cancel,
        ))
        .await;
    }
    let mut opts = opts.with_jar();
    if saved.asked_as_mdm
        && let Some(agent) = opts.agent_fallback.take()
    {
        opts.user_agent = agent;
    }
    // Only MDM's own name was answered (#1422, #3470), for this download or for its site earlier
    // this session: it goes on under it.
    if !saved.browser_like
        && (saved.asked_as_own || crate::agent::own_for(&saved.url))
        && let Some(own) = own_agent(&opts, &headers)
    {
        shared.event(
            "Going on under Mister Download Manager's own name, which the site answered before",
        );
        opts = speaking_own(&opts, own);
    }
    // #1660: its host refused the link over one IP family and answered over the other: this
    // run asks over that one too.
    if let (Some(v4), Some(host)) = (saved.ipv4, saved.final_url.host_str()) {
        opts.keep_family(host, v4);
        shared.event(format!(
            "Going on over {}: {host} refused the link over {}",
            family_name(v4),
            family_name(!v4)
        ));
    }
    shared.limiter.set(opts.speed_limit);
    let bad = |what: &str| Error::BadState(format!("{}: {what}", state_file.display()));
    if state_file != state_path(&saved.dest) {
        return Err(bad("does not belong to the file it names"));
    }
    // Stopped a moment ago and still saving (#1328): it goes on from the state saved last.
    let settled = after_settling(&Destination::File(saved.dest.clone()), &cancel).await?;
    let _state_lock = state_lock_for(&state_file, &saved.dest)?;
    let saved = if settled {
        ResumeState::load(&state_file).map_err(Error::BadState)?
    } else {
        saved
    };
    // Repaired without comparing every byte: only its checksum can tell whether it is whole.
    if saved.repair_unverified && !proves(opts.checksum.as_ref().or(saved.checksum.as_ref())) {
        return Err(bad(REPAIR_NEEDS_CHECKSUM));
    }
    // It may be asked at once where its way led, without the addresses before.
    let mut opts = opts.after_https(saved.came_over_https);
    if state_file != state_path(&saved.dest) {
        return Err(bad("does not belong to the file it names"));
    }
    // #2996: its server serves the file in pieces only; it is asked so again.
    if opts.request_cap.is_none()
        && let Some(cap) = saved.request_cap.filter(|c| *c > 0)
    {
        opts.request_cap = Some(cap);
        shared.event(format!(
            "Going on in pieces of {}, as its server serves the file",
            disk::human(cap)
        ));
    }
    let _reservation =
        naming::reserve(&saved.dest).ok_or_else(|| Error::InUse(saved.dest.clone()))?;
    let part = naming::part_path(&saved.dest);
    let mut planner = Planner::resume(saved.size, opts.min_split, &saved.segments)
        .map_err(|_| bad("segments do not cover the file"))?;
    let checksum = opts.checksum.clone().or_else(|| saved.checksum.clone());
    // A crash between the final rename and removing the state leaves every segment committed.
    // Size alone also fits an old file or a preallocated part renamed before it was finished.
    if planner.is_complete()
        && !crate::docs::exists(&part)
        && crate::docs::len(&saved.dest).is_ok_and(|n| n == saved.size)
    {
        {
            // How far the check is, is shown of the size (`Shared::snapshot`).
            let mut v = shared.view.lock().unwrap();
            v.file = Some(saved.dest.clone());
            v.size = Some(saved.size);
        }
        check_file(&shared, saved.dest.clone(), checksum.as_ref()).await?;
        let _ = std::fs::remove_file(&state_file);
        shared.set_state(State::Completing);
        return Ok(Outcome {
            path: saved.dest,
            size: saved.size,
            checksum_warning: shared.view.lock().unwrap().checksum_warning,
            size_unchecked: false,
        });
    }
    // The download began there: no credentials over plain HTTP if that was HTTPS.
    if let Some(jar) = &opts.cookie_jar {
        jar.note(&saved.url);
    }
    // Signed links from a redirect expire: ask the original address again for today's target
    // (it must still be the same file), else keep the stored one.
    let as_get = AsGet::default();
    let seen = shared.seen.get_or_init(Default::default).clone();
    let client = client(&opts, &saved.url, &as_get, &seen)?;
    // Only the browser-like connection got past the site's bot check (#668): it goes on with
    // it, at the address it had (MDM's own connection would be refused); its first connection
    // asks for its part before the others follow (`wait_for_ranges`).
    // So does one whose site rule asks for it (#1778).
    let browser_like = saved.browser_like || opts.browser_first && opts.post.is_none();
    let browser = match browser_like && crate::browserlike::AVAILABLE {
        true => Some(Arc::new(crate::browserlike::Browser::new(
            &opts,
            &saved.final_url,
            &headers,
        )?)),
        false => None,
    };
    if browser.is_some() {
        shared.event(if saved.browser_like {
            "Going on the way a browser connects, as the site's bot check asked"
        } else {
            "Going on the way a browser connects, as its site rule says"
        });
    }
    // Through a service account (#44), the service is asked for today's link even when the
    // state holds none of its links (the download went directly until now).
    let refreshed =
        if browser.is_none() && (saved.url != saved.final_url || opts.unlocker.is_some()) {
            let post = opts.post.as_ref();
            let agent = opts.site_agent();
            refresh_final_url(
                &client,
                &saved.url,
                &headers,
                post,
                agent,
                saved.size,
                &cancel,
                opts.unlocker.as_ref(),
                &shared,
                opts.cookie_jar.as_deref(),
            )
            .await
        } else {
            None
        };
    // A POST download's target is asked with GET when its redirects turned it into one.
    let (url, final_get, refreshed_headers) = match refreshed {
        Some((url, h)) => (url.clone(), as_get.contains(&url), Some(h)),
        None => (saved.final_url.clone(), saved.final_get, None),
    };
    let origin = origin_of(
        &saved.url,
        &headers,
        &url,
        browser.is_some(),
        &pages_of(&opts, &opts.headers_at(&saved.url, &headers)),
    );
    // Credentials stay with the host they were given for (the refresh's own way there scoped
    // them as it went).
    let at_browser_final = saved.at_browser_final && refreshed_headers.is_none();
    if at_browser_final {
        opts.referer_page = referer_of(&headers);
    }
    headers = refreshed_headers.unwrap_or_else(|| match at_browser_final {
        // Where the browser's download ended: asked as the first time.
        true => headers_at_end(&headers, &saved.url, &url),
        false => scoped_headers(&headers, &saved.url, &url),
    });
    let post = post_for(&opts, final_get, &mut headers);
    let file = crate::docs::open_rw(&part).map_err(|e| bad(&format!("part file: {e}")))?;
    if file.metadata()?.len() != saved.size {
        return Err(bad("part file has the wrong size"));
    }
    // Whether FTP's server already tells the file for the one on disk; else the first answer
    // tells it, or a comparison (`Ctx::vouched`).
    let mut known = false;
    // FTP: the server's size and modification time must still be those of the data on disk.
    let ftp = if crate::ftp::is_ftp(&url) {
        let site = Arc::new(crate::ftp::Site::new(&url, &headers, &opts)?);
        match cancellable(&cancel, site.check()).await {
            Ok(facts) => {
                let modified = facts.modified.map(httpdate::fmt_http_date);
                let time_changed = !opts.ignore_mtime
                    && modified.is_some()
                    && saved.validators.last_modified.is_some()
                    && modified != saved.validators.last_modified;
                if time_changed || facts.size.is_some_and(|n| n != saved.size) {
                    return Err(Error::FileChanged);
                }
                known = !opts.ignore_mtime
                    && modified.is_some()
                    && modified == saved.validators.last_modified;
            }
            // Not answering now: the connections retry, and each checks its overlap.
            Err(e) if e.transient() => {}
            Err(e) => return Err(enrich_cert(e, &seen)),
        }
        Some(site)
    } else {
        None
    };
    shared.event(format!(
        "Resuming: {} of {} on disk, from {}",
        disk::human(saved.downloaded()),
        disk::human(saved.size),
        url.host_str().unwrap_or("?"),
    ));
    // Until the first answer says how long the server takes (`Ctx::answered_in`).
    planner.set_preempt_after(PREEMPT_MIN);
    planner.set_sequential(shared.sequential.load(Ordering::Relaxed));
    *shared.planner.lock().unwrap() = Some(planner);
    {
        let mut v = shared.view.lock().unwrap();
        v.state = State::Downloading;
        v.file = Some(saved.dest.clone());
        v.size = Some(saved.size);
        v.resumable = Some(true);
    }
    let file = Arc::new(file);
    let (dest, size) = (saved.dest.clone(), saved.size);
    // Given again by whoever resumes, as the headers are: not in the resume state.
    let replace = opts.replace_existing;
    let web_page_ok = expects_web_page(&dest, saved.content_type.as_deref());
    // #2643: compressed for the way when it was first served: uncompressed once every byte is in.
    take_coding(&shared, &saved_coding(&saved), &dest, Some(size));
    // The server's type for it then stands for the browser's (#701).
    let never_page = never_a_page(
        saved.content_type.as_deref(),
        &dest.file_name().unwrap_or_default().to_string_lossy(),
    );
    let ctx = Arc::new(Ctx {
        client,
        validators: Mutex::new({
            let mut v = saved.validators.clone();
            if opts.ignore_mtime {
                v.last_modified = None;
            }
            v
        }),
        // A POST's ranges may never have been tried (it came on one connection): one
        // connection asks first, the others follow its 206. So does the browser-like
        // connection's (#668), which may have come on one connection too.
        wait_for_ranges: (post.is_some() || browser.is_some()) && ftp.is_none(),
        target: Mutex::new(Target {
            url,
            headers,
            post,
            generation: 0,
            mirror: None,
            at_browser_final,
        }),
        origin,
        refreshed: Default::default(),
        answered: Default::default(),
        asking: Default::default(),
        asked: Default::default(),
        size,
        file: file.clone(),
        opts,
        shared: shared.clone(),
        cancel: cancel.child_token(),
        stop: cancel.clone(),
        // Ranges worked before: a 200 now is a changed file or a range-less edge.
        ranges: AtomicU8::new(RANGES_YES),
        advertised: true,
        range_answered: Default::default(),
        digest_learned: Default::default(),
        vetting: Default::default(),
        vouched: Mutex::new(Vouched::new(saved.bytes_from.clone(), known)),
        comparing: Default::default(),
        compared: Default::default(),
        as_get,
        web_page_ok,
        never_page,
        ftp,
        browser,
        answer_time_unknown: AtomicBool::new(true),
        probe_answered: None,
    });
    let stamp = ctx
        .opts
        .server_time
        .then(|| ctx.validators.lock().unwrap().last_modified.clone())
        .flatten()
        .and_then(|lm| httpdate::parse_http_date(&lm).ok());
    let keep = ctx.opts.keep_state;
    segmented(ctx, saved, None).await?;
    verify_part(&shared, &dest, checksum.as_ref()).await?;
    let (file, size) = decode_part(&shared, file, &dest, size, checksum.as_ref()).await?;
    finish(&shared, file, &dest, size, stamp, replace, keep)
}

/// What a resume that stopped as changed can offer for a validator-less unfinished download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepairOffer {
    /// Bytes already on disk.
    pub saved: u64,
    /// Bytes still missing.
    pub missing: u64,
}

/// The repair offer for a state whose resume stopped with `Error::FileChanged`, or None when
/// the state is not eligible: no saved bytes, validators/digests that can tell the file, a
/// different source address, a form POST, a browser-like connection, or a non-HTTP download.
pub fn repair_offer(state_file: &Path, opts: &Options) -> Result<Option<RepairOffer>, Error> {
    let saved = ResumeState::load(state_file).map_err(Error::BadState)?;
    if state_file != state_path(&saved.dest) || !repair_eligible(&saved, opts) {
        return Ok(None);
    }
    let have = saved.downloaded();
    Ok(Some(RepairOffer {
        saved: have,
        missing: saved.size.saturating_sub(have),
    }))
}

/// Whether a state may be offered repair: some bytes saved, HTTP(S) without a form POST or a
/// browser-like connection, bytes from its own current address, and no validators or digests
/// that can tell the file's version.
fn repair_eligible(saved: &ResumeState, opts: &Options) -> bool {
    if opts.post.is_some()
        || !supported(&saved.final_url)
        || crate::ftp::is_ftp(&saved.final_url)
        || saved.browser_like
        || saved
            .bytes_from
            .as_ref()
            .is_some_and(|from| *from != saved.final_url)
    {
        return false;
    }
    let v = &saved.validators;
    !(v.etag.is_some() || v.last_modified.is_some() || !v.digests.is_empty() || v.by_copies())
        && saved.downloaded() > 0
}

/// The state's exclusive writer lock, or `Error::InUse` naming the file whose state is held.
fn state_lock_for(state_file: &Path, owner: &Path) -> Result<crate::state::StateLock, Error> {
    crate::state::StateLock::acquire(state_file)?.ok_or_else(|| Error::InUse(owner.to_owned()))
}

/// How a damaged unfinished download is repaired.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RepairMode {
    /// Safe: every saved byte is downloaded again, so no unchecked byte can survive.
    Safe,
    /// Unsafe: only the damage found at sampled places and what is missing are fetched. Needs the
    /// file's checksum: the finished file is kept as complete only when it matches.
    Unsafe,
}

/// Why an unsafe repair, or the resume after one, doesn't go on without a checksum.
const REPAIR_NEEDS_CHECKSUM: &str = "a repair that doesn't compare every byte needs the file's checksum, to prove the finished file is whole; give one, or repair it by downloading every byte again (safe)";

/// Whether `hash` can prove a repaired file: one the user gave or the site published, which a
/// file must match to complete. The server's own only warns (`check_file`).
fn proves(hash: Option<&crate::verify::Hash>) -> bool {
    hash.is_some_and(crate::verify::Hash::binding)
}

/// What [`repair_state`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepairReport {
    /// How the state was repaired.
    pub mode: RepairMode,
    /// Ranges marked to fetch again (file order, disjoint).
    pub ranges: Vec<(u64, u64)>,
    /// Their bytes in all.
    pub again: u64,
    /// Bytes still to download once the state is repaired (the ranges above and what was never
    /// downloaded yet).
    pub missing: u64,
}

/// Repair an unfinished download whose server gives nothing to tell the file by, where resuming
/// would otherwise stop as "the file changed on the server".
///
/// `RepairMode::Safe` resets every saved byte to fetch again, so no unchecked byte survives.
/// `RepairMode::Unsafe` compares the sampled places and overlap checks, keeps the bytes that
/// agree, and leaves only the differing ranges (expanded to their edges) to fetch again. It needs
/// the file's checksum (`Options::checksum`, else the one saved with the state) and refuses to
/// start without: damage between the sampled places shows only there. It also refuses a state
/// that differs in more than a quarter of the sampled places (`Error::FileChanged`). With so
/// little saved that all of it would be compared, comparing asks the server for every saved byte
/// and then for the damaged ones again: the whole file is fetched instead, as by `Safe`, which the
/// report then says. The state file is rewritten in place for the following resume, also from the
/// app.
pub async fn repair_state(
    state_file: &Path,
    headers: HeaderMap,
    opts: Options,
    mode: RepairMode,
) -> Result<RepairReport, Error> {
    repair_state_with_cancel(state_file, headers, opts, mode, &CancellationToken::new()).await
}

/// [`repair_state`], stopping when `cancel` is cancelled.
async fn repair_state_with_cancel(
    state_file: &Path,
    headers: HeaderMap,
    opts: Options,
    mode: RepairMode,
    cancel: &CancellationToken,
) -> Result<RepairReport, Error> {
    let bad = |what: &str| Error::BadState(format!("{}: {what}", state_file.display()));
    let mut saved = ResumeState::load(state_file).map_err(Error::BadState)?;
    if state_file != state_path(&saved.dest) {
        return Err(bad("does not belong to the file it names"));
    }
    let _state_lock = state_lock_for(state_file, &saved.dest)?;
    if mode == RepairMode::Unsafe && !proves(opts.checksum.as_ref().or(saved.checksum.as_ref())) {
        return Err(bad(REPAIR_NEEDS_CHECKSUM));
    }
    if !supported(&saved.final_url) || crate::ftp::is_ftp(&saved.final_url) {
        return Err(bad("only an HTTP or HTTPS download can be re-checked"));
    }
    if opts.post.is_some() {
        return Err(bad("a form's POST download can't be re-checked"));
    }
    let part = naming::part_path(&saved.dest);
    let file = crate::docs::open_rw(&part).map_err(|e| bad(&format!("part file: {e}")))?;
    if file.metadata()?.len() != saved.size {
        return Err(bad("part file has the wrong size"));
    }
    if !repair_eligible(&saved, &opts) {
        return Err(Error::FileChanged);
    }
    let mode = if saved.downloaded() <= crate::kept::WHOLE {
        RepairMode::Safe
    } else {
        mode
    };
    if mode == RepairMode::Safe {
        let all = saved.size;
        saved.segments = vec![crate::planner::SavedSegment {
            start: 0,
            cursor: 0,
            end: all,
        }];
        saved.repair_unverified = false;
        if opts.checksum.is_some() {
            saved.checksum = opts.checksum.clone();
        }
        saved.write(state_file)?;
        return Ok(RepairReport {
            mode,
            ranges: (all > 0).then_some((0, all)).into_iter().collect(),
            again: all,
            missing: all,
        });
    }
    let opts = opts.with_jar().after_https(saved.came_over_https);
    let seen = Arc::new(crate::server::ServerSeen::default());
    let client = client(&opts, &saved.final_url, &AsGet::default(), &seen)?;
    let headers = scoped_headers(&headers, &saved.url, &saved.final_url);
    let url = saved.final_url.clone();
    let ranges = repair_disk(&client, &url, &headers, &opts, &mut saved, &file, cancel).await?;
    let was_unverified = saved.repair_unverified;
    let old_checksum = saved.checksum.clone();
    saved.repair_unverified = true;
    if opts.checksum.is_some() {
        saved.checksum = opts.checksum.clone();
    }
    if !ranges.is_empty() || !was_unverified || saved.checksum != old_checksum {
        saved.write(state_file)?;
    }
    Ok(RepairReport {
        mode,
        again: ranges.iter().map(|(a, b)| b - a).sum(),
        missing: saved.size - saved.downloaded(),
        ranges,
    })
}

/// Follow the original address again (with its own headers, and a POST download's body) as the
/// first request did (`get`: redirects, waiting pages, a site's own steps) and return where it
/// leads now, if that is still the same file: a ranged answer with the saved size; with the
/// headers to go on with there. None keeps the stored address (no redirect any more, a different
/// file, or the site is unreachable).
#[allow(clippy::too_many_arguments)]
async fn refresh_final_url(
    client: &Client,
    origin: &Url,
    headers: &HeaderMap,
    post: Option<&Bytes>,
    site_agent: bool,
    size: u64,
    cancel: &CancellationToken,
    unlocker: Option<&Arc<dyn crate::unlock::Unlocker>>,
    shared: &Shared,
    jar: Option<&crate::cookies::CookieJar>,
) -> Option<(Url, HeaderMap)> {
    // Through a service account (#44): the service gives today's direct link (the host's link
    // itself leads to its web page); the host's cookies and logins stay with the host.
    let unlocked = match unlocker.filter(|_| post.is_none()) {
        Some(u) => unlock_noted(u, origin, Some(shared), cancel)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let (target, mut asked) = match &unlocked {
        Some(u) => (u.url.clone(), u.headers.clone()),
        None => (origin.clone(), headers.clone()),
    };
    asked.insert(header::RANGE, HeaderValue::from_static("bytes=0-0"));
    let (resp, mut headers, _) = get(client, target, asked, post, site_agent, false, jar, cancel)
        .await
        .ok()?;
    headers.remove(header::RANGE);
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let (_, _, total) = parse_content_range(resp.headers()).ok()?;
    let url = resp.url().clone();
    if total != Some(size) {
        return None;
    }
    // Read to its end (one byte), the connection goes back to the pool, where a connection that
    // asks for its part after it has gone back takes it rather than opening one more (two round
    // trips to a far server, #1328).
    let mut resp = resp;
    let mut read = 0;
    while read < PAGE_SNIFF_BYTES
        && let Ok(Some(chunk)) = cancellable(cancel, async { Ok(resp.chunk().await?) }).await
    {
        read += chunk.len();
    }
    Some((url, headers))
}

/// Check the finished part file against `hash`, as [`check_file`] does. A file sent compressed
/// (#2643) is checked now against the server's own hash only, which is of the bytes as sent; the
/// user's or a published one is of the file itself, checked once it is uncompressed
/// ([`decode_part`]).
async fn verify_part(
    shared: &Shared,
    dest: &Path,
    hash: Option<&crate::verify::Hash>,
) -> Result<(), Error> {
    let after_decoding = hash.is_some_and(crate::verify::Hash::binding)
        && !shared.decode.lock().unwrap().is_empty()
        && !shared.kept.load(Ordering::Relaxed);
    if after_decoding {
        shared.every_byte_in();
        return Ok(());
    }
    check_file(shared, naming::part_path(dest), hash).await
}

/// Check the finished file against `hash` (at most two files at once: it reads them
/// whole). No hash, nothing to do. A file that doesn't match a hash the user gave or the site
/// published fails ([`Error::ChecksumMismatch`]); one that doesn't match the server's own
/// announcement goes on to complete, with a warning (#2064, [`Snapshot::checksum_warning`]).
async fn check_file(
    shared: &Shared,
    path: PathBuf,
    hash: Option<&crate::verify::Hash>,
) -> Result<(), Error> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    shared.every_byte_in();
    let Some(hash) = hash.cloned() else {
        return Ok(());
    };
    // Stopped and kept (#1780): the part of the stream that arrived, never what a checksum
    // was given for.
    if shared.kept.load(Ordering::Relaxed) {
        shared.event("Not checked against its checksum: stopped and kept before its end");
        return Ok(());
    }
    shared.set_state(State::Verifying);
    let _slot = SLOTS.acquire().await.map_err(|_| Error::Cancelled)?;
    let (algo, binding) = (hash.algo, hash.binding());
    // Counted as it reads (#736): the progress window and the list show how far it is.
    let checked = shared.checked.clone();
    checked.store(0, Ordering::Relaxed);
    let ok =
        tokio::task::spawn_blocking(move || crate::verify::matches_counted(&path, &hash, &checked))
            .await
            .expect("verifier panicked")?;
    if ok {
        shared.event(format!("Checksum verified ({})", algo.name()));
        Ok(())
    } else if binding {
        Err(Error::ChecksumMismatch(algo.name()))
    } else {
        // The server's own: it may be of the object as stored (encoded, #2064), not of what it
        // sent. IDM checks none; the file is kept, and the download says so.
        shared.event(format!(
            "Downloaded, but the server's {} checksum didn't match; the file may still be fine",
            algo.name()
        ));
        shared.view.lock().unwrap().checksum_warning = Some(algo);
        Ok(())
    }
}

/// The content codings of a download's answer with headers `h`, saved as `dest`, as
/// `coding::plan` takes them (#2643): what [`decode_part`] undoes once every byte is in, said in
/// its log. None for a file whose `size` is said to be 0: no byte is no stream to uncompress.
fn take_coding(shared: &Shared, h: &HeaderMap, dest: &Path, size: Option<u64>) {
    use crate::coding::Plan;
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let decode = match crate::coding::plan(h, &name) {
        Plan::Plain => Vec::new(),
        Plan::Decode(_) if size == Some(0) => Vec::new(),
        Plan::Decode(list) => {
            shared.event(format!(
                "The server sends the file compressed ({}): it is uncompressed once it has arrived",
                coding_names(&list)
            ));
            list
        }
        Plan::Compressed(c) => {
            shared.event(format!(
                "The server sends it as {}, and the file is itself compressed so: saved as it comes",
                c.name()
            ));
            Vec::new()
        }
        Plan::Unknown(sent) => {
            shared.event(format!(
                "The server sends it with a content coding Mister Download Manager doesn't know \
                 ({sent}): saved as it comes, which may not be the file itself"
            ));
            Vec::new()
        }
    };
    *shared.decode.lock().unwrap() = decode;
}

/// `Content-Encoding` as an answer sends it (its lines joined), for the resume state.
fn content_encoding(h: &HeaderMap) -> Option<String> {
    let all: Vec<String> = h
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_owned())
        .filter(|v| !v.is_empty())
        .collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// The headers of a resumed download's first answer that decide its coding (`take_coding`): its
/// `Content-Encoding` and `Content-Type`, as its resume state kept them.
fn saved_coding(saved: &ResumeState) -> HeaderMap {
    let mut h = HeaderMap::new();
    let mut put = |name: header::HeaderName, v: Option<&str>| {
        if let Some(v) = v.and_then(|v| header_value(v).ok()) {
            h.insert(name, v);
        }
    };
    put(header::CONTENT_ENCODING, saved.content_encoding.as_deref());
    put(header::CONTENT_TYPE, saved.content_type.as_deref());
    h
}

fn coding_names(list: &[crate::coding::Coding]) -> String {
    list.iter().map(|c| c.name()).collect::<Vec<_>>().join(", ")
}

/// Undo the content codings the file was sent with (#2643, `Shared::decode`), once every byte is
/// in and checked against the server's own hash (of the bytes as sent): the part file becomes the
/// file itself, the download's size the decoded one, and a hash the user gave (or a published
/// one) is checked on it. A file sent as it is goes on as it is. A part that doesn't uncompress
/// fails the download ([`Error::Undecodable`]) and stays as it came.
async fn decode_part(
    shared: &Shared,
    file: Arc<File>,
    dest: &Path,
    size: u64,
    hash: Option<&crate::verify::Hash>,
) -> Result<(Arc<File>, u64), Error> {
    let codings = shared.decode.lock().unwrap().clone();
    if codings.is_empty() {
        return Ok((file, size));
    }
    // Stopped and kept (#1780): the start of a stream, which can't be whole.
    if shared.kept.load(Ordering::Relaxed) {
        shared.event("Not uncompressed: stopped and kept before its end");
        return Ok((file, size));
    }
    shared.set_state(State::Completing);
    let file = Arc::try_unwrap(file).map_err(|_| io::Error::other("part file still in use"))?;
    file.set_len(size)?;
    crate::disk::flush(&file)?;
    drop(file);
    let part = naming::part_path(dest);
    let temp = {
        let mut t = part.clone().into_os_string();
        t.push(".decoding");
        PathBuf::from(t)
    };
    let read = shared.checked.clone();
    read.store(0, Ordering::Relaxed);
    let job = (part.clone(), temp.clone(), codings.clone());
    let decoded = tokio::task::spawn_blocking(move || {
        crate::coding::decode_file(&job.0, &job.1, &job.2, &read)
    })
    .await
    .expect("decoder panicked");
    let decoded = match decoded {
        Ok(d) => d,
        Err(e) => {
            let _ = crate::docs::remove_file(&temp);
            return Err(match e {
                crate::coding::DecodeError::Io(e) => e.into(),
                crate::coding::DecodeError::Data(coding, detail) => {
                    Error::Undecodable { coding, detail }
                }
            });
        }
    };
    // The file itself in the part's place (a rename replaces a file on every system; through a
    // folder's granted access the part file goes first, `docs::replace_own`).
    let renamed = craft_atomic::retry_rename(craft_atomic::RenameRetry::platform(), || {
        crate::docs::replace_own(&temp, &part)
    });
    if let Err(e) = renamed {
        // Through a folder's granted access the part file went first: the uncompressed file is
        // then all there is of the download, kept (#3243).
        if crate::docs::exists(&part) {
            let _ = crate::docs::remove_file(&temp);
        } else {
            shared.event(format!("Kept the uncompressed file at {}", temp.display()));
        }
        return Err(e.into());
    }
    let file = crate::docs::open_rw(&part)?;
    shared.event(format!(
        "Uncompressed ({}): {} from the {} that arrived",
        coding_names(&codings),
        disk::human(decoded.size),
        disk::human(size)
    ));
    if decoded.trailing > 0 {
        shared.event(format!(
            "Left out {} after the end of the compressed data",
            disk::human(decoded.trailing)
        ));
    }
    // Its size is the file's now, not the bytes the server counted.
    *shared.planner.lock().unwrap() = None;
    {
        let mut v = shared.view.lock().unwrap();
        v.size = Some(decoded.size);
        v.downloaded = decoded.size;
        v.segments.clear();
    }
    if let Some(hash) = hash.filter(|h| h.binding()) {
        check_file(shared, part, Some(hash)).await?;
    }
    Ok((Arc::new(file), decoded.size))
}

/// Flush and rename the part file to its final name. With `replace` (`Options::replace_existing`)
/// a file at `dest` is replaced now, as the download completes. With `keep`
/// (`Options::keep_state`), its last resume state is handed back ([`Snapshot::kept`]).
fn finish(
    shared: &Shared,
    file: Arc<File>,
    dest: &Path,
    size: u64,
    stamp: Option<std::time::SystemTime>,
    replace: bool,
    keep: bool,
) -> Result<Outcome, Error> {
    shared.every_byte_in();
    shared.set_state(State::Completing);
    let file = Arc::try_unwrap(file).map_err(|_| io::Error::other("part file still in use"))?;
    file.set_len(size)?;
    // Every byte is written: a normal file again (nothing left to allocate).
    if size >= sparse::MIN_SIZE {
        sparse::set(&file, false);
    }
    crate::disk::flush(&file)?;
    // The server's date (Options::server_time), set before the rename moves the file.
    if let Some(t) = stamp {
        let times = std::fs::FileTimes::new().set_modified(t).set_accessed(t);
        #[cfg(windows)]
        let times = {
            use std::os::windows::fs::FileTimesExt;
            times.set_created(t)
        };
        let _ = file.set_times(times);
    }
    drop(file);
    let part = naming::part_path(dest);
    let original = dest;
    let numbered = || {
        let dir = original.parent().unwrap_or(Path::new("."));
        let name = original
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download");
        naming::unique_path(dir, name)
    };
    // Where the file is now: `to`, or a free variant of it when the system refused the rename
    // and it was copied to a file of MDM's own (#2638, `Finished::Copied`).
    let rename = |to: &Path| -> io::Result<PathBuf> {
        match finish_part(&part, to)? {
            Finished::Renamed => Ok(to.to_owned()),
            Finished::Elsewhere(at) => Ok(at),
            Finished::Copied(at, part_left) => {
                shared.event(format!(
                    "The system refused to rename the finished part file (it belongs to an \
                     earlier install of MDM): copied to {}{}",
                    at.display(),
                    if part_left {
                        "; the part file is left, as it may not be deleted"
                    } else {
                        ""
                    }
                ));
                Ok(at)
            }
        }
    };
    let dest = match final_place(dest, replace) {
        // Through a folder's granted access a file that took the name meanwhile isn't replaced
        // (`docs::rename_new`): the next free numbered name instead.
        Final::Free => match rename(dest) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && crate::docs::covered(dest) => {
                rename(&numbered())?
            }
            done => done?,
        },
        // The user chose to replace it (`Options::replace_existing`): renamed over it (on every
        // system `rename` replaces a file). One that can't be (open in another program,
        // read-only) is kept: the download is saved beside it, numbered.
        Final::Replace => match rename(dest) {
            Ok(at) if at == dest => {
                shared.event(format!("Replaced the file that was at {}", dest.display()));
                at
            }
            Ok(at) => at,
            Err(e) => {
                let other = numbered();
                shared.event(format!(
                    "Could not replace {} ({e}): saved as {}",
                    dest.display(),
                    other.display()
                ));
                rename(&other)?
            }
        },
        // Never replace a file that appeared at the destination meanwhile (rename replaces on
        // Windows): take the next free numbered name instead.
        Final::Numbered => rename(&numbered())?,
    };
    // Only now is the resume state obsolete. Kept, it is the one a re-fetch of damaged parts
    // goes on from (#1661): only a whole one, of a download not known to refuse ranges (a
    // resume takes a server's full answer for a changed file and stops), at the file's place
    // now.
    let state = state_path(original);
    // Uncompressed (#2643): its resume state is of the bytes as sent, not of the file.
    if keep
        && shared.decode.lock().unwrap().is_empty()
        && shared.view.lock().unwrap().resumable != Some(false)
        && let Ok(mut s) = ResumeState::load(&state)
        && s.size == size
        && s.downloaded() == size
    {
        s.dest = dest.clone();
        shared.view.lock().unwrap().kept = Some(Arc::new(s));
    }
    let _ = std::fs::remove_file(state);
    let checksum_warning = shared.view.lock().unwrap().checksum_warning;
    Ok(Outcome {
        path: dest,
        size,
        checksum_warning,
        size_unchecked: false,
    })
}

/// What became of a finished part file ([`finish_part`]).
#[derive(Debug, PartialEq, Eq)]
enum Finished {
    /// It is the file now, under the name asked for (or a second name of its data, #1682).
    Renamed,
    /// The system refused to rename it (Android: it belongs to an earlier install, #2638): its
    /// bytes were copied to a new file of MDM's own there, under the name asked for or a free
    /// variant of it; `true` when the part file couldn't be deleted after.
    Copied(PathBuf, bool),
    /// Renamed through a folder's granted access to a free variant of the name asked for, which
    /// the provider chose as another file took that name meanwhile (#3243).
    Elsewhere(PathBuf),
}

/// `part` renamed to `to`, tried again while an antivirus scanner or an indexer briefly holds it
/// (Windows). A program that keeps it open and won't let it be renamed (a video player Preview
/// opened it in, #1682) doesn't fail the finished download: `to` becomes a second name of the
/// data (a copy where the drive has no hard links: FAT32, exFAT), and `part` goes when it can
/// (the app removes it once the program lets go). A rename the system refuses outright because
/// the part file isn't MDM's any more (Android's shared storage after a reinstall, #2638)
/// doesn't either: its bytes are copied to a file MDM makes ([`copy_to_own`]).
fn finish_part(part: &Path, to: &Path) -> io::Result<Finished> {
    // Through a folder's granted access (#3243): renamed by the provider, which never replaces a
    // file (`AlreadyExists` then), possibly to a free variant of the name it chose.
    if let Some(renamed) = crate::docs::rename_new(part, to) {
        let at = renamed?;
        return Ok(if at == to {
            Finished::Renamed
        } else {
            Finished::Elsewhere(at)
        });
    }
    finish_part_with(part, to, owner_refused, |part, to| {
        craft_atomic::retry_rename(craft_atomic::RenameRetry::platform(), || {
            std::fs::rename(part, to)
        })
    })
}

/// Android's shared storage (#2638): each file in the Download folder belongs to the app that
/// made it, and Android takes MDM's old files away from it when it is reinstalled (or the full
/// and Play editions, one package name, are swapped). Such a file can still be read and written,
/// but renaming it is refused with EPERM. Elsewhere a refused rename is the error it is.
fn owner_refused(e: &io::Error) -> bool {
    #[cfg(target_os = "android")]
    {
        // EPERM (Linux's 1).
        e.raw_os_error() == Some(1)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = e;
        false
    }
}

/// [`finish_part`] with its rename and what counts as the owner's refusal given (a test refuses
/// it as Android does).
fn finish_part_with(
    part: &Path,
    to: &Path,
    refused: impl Fn(&io::Error) -> bool,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<Finished> {
    match rename(part, to) {
        Ok(()) => Ok(Finished::Renamed),
        Err(e) if refused(&e) => match copy_to_own(part, to) {
            Ok(at) => {
                let part_left = std::fs::remove_file(part).is_err();
                Ok(Finished::Copied(at, part_left))
            }
            // The rename's refusal is what went wrong.
            Err(_) => Err(e),
        },
        Err(e) => finish_held(part, to, e).map(|()| Finished::Renamed),
    }
}

/// `part`'s bytes (and date) copied to a new file beside it that MDM makes, so owns: `to`, or
/// the first free `name (n).ext` when `to` is taken, including by a file the system hides
/// (another app's, Android) or won't let MDM make. Where it went; nothing is left of a copy that
/// failed.
fn copy_to_own(part: &Path, to: &Path) -> io::Result<PathBuf> {
    let dir = to.parent().unwrap_or(Path::new("."));
    let name = to
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download");
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    // Another download's place (its part or resume state) is not free either.
    let free = |p: &Path| !p.exists() && !naming::part_path(p).exists() && !state_path(p).exists();
    let candidates = std::iter::once(to.to_owned()).chain(
        (1u32..=999)
            .map(|n| dir.join(format!("{stem} ({n}){ext}")))
            .filter(|p| free(p)),
    );
    let mut src = File::open(part)?;
    let modified = src.metadata().and_then(|m| m.modified()).ok();
    let mut last = None;
    for at in candidates {
        let mut out = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&at)
        {
            Ok(f) => f,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) =>
            {
                last = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        let copied = io::copy(&mut src, &mut out).and_then(|_| {
            if let Some(t) = modified {
                let _ = out.set_times(std::fs::FileTimes::new().set_modified(t));
            }
            crate::disk::flush(&out)
        });
        return match copied {
            Ok(()) => Ok(at),
            Err(e) => {
                drop(out);
                let _ = std::fs::remove_file(&at);
                Err(e)
            }
        };
    }
    Err(last.unwrap_or_else(|| io::Error::other("no free name to copy the finished file to")))
}

/// A rename that failed for `e`: on Windows, a part file a program holds open (#1682) finishes
/// as a second name of its data, or a copy.
fn finish_held(part: &Path, to: &Path, e: io::Error) -> io::Result<()> {
    // ERROR_SHARING_VIOLATION
    if !(cfg!(windows) && e.raw_os_error() == Some(32) && !to.exists()) {
        return Err(e);
    }
    if std::fs::hard_link(part, to).is_err()
        && let Err(c) = std::fs::copy(part, to)
    {
        let _ = std::fs::remove_file(to);
        return Err(c);
    }
    let _ = std::fs::remove_file(part);
    Ok(())
}

/// Whether a new download to `dest` may replace the file at its place
/// ([`Options::replace_existing`]): never one the server names in a folder.
fn replaces(dest: &Destination, opts: &Options) -> bool {
    opts.replace_existing && !matches!(dest, Destination::Dir(_))
}

/// What a finished download's part file becomes ([`final_place`]).
#[derive(Debug, PartialEq, Eq)]
enum Final {
    /// Nothing is at its name: it takes it.
    Free,
    /// A file is there that the user chose to replace (`Options::replace_existing`).
    Replace,
    /// Something is there that it may not replace: the next free numbered name.
    Numbered,
}

/// Where a download finishing at `dest` goes, `replace` being `Options::replace_existing`. A
/// folder at that name is never replaced.
fn final_place(dest: &Path, replace: bool) -> Final {
    if !crate::docs::exists(dest) {
        Final::Free
    } else if replace && !crate::docs::is_dir(dest) && !crate::docs::covered(dest) {
        Final::Replace
    } else {
        Final::Numbered
    }
}

/// Run the connections with the resume state saved every `save_interval`, and once more when
/// they stop. The state file is removed when the download completes.
async fn segmented(
    ctx: Arc<Ctx>,
    mut saved: ResumeState,
    first: Option<Body>,
) -> Result<(), Error> {
    let path = state_path(&saved.dest);
    let dest = saved.dest.clone();
    let mut synced = Synced {
        at: std::time::Instant::now(),
        bytes: saved.downloaded(),
        took: Duration::ZERO,
        covered: 0,
    };
    let interval = ctx.opts.save_interval;
    ctx.shared
        .ceiling
        .store(hold_ceiling(crate::ram::available()), Ordering::Relaxed);
    // Asked to stop while the connections ran (`Shared::stopping`).
    let mut told = false;
    let result = {
        // Saves until told to stop or a save fails (resolving to that error). It stops only
        // between saves: a save's blocking write can't be cancelled, so dropping the saver
        // mid-save would leave that write running after the download has returned, writing a
        // stale state file next to a finished or already resumed download (#106).
        let stop = CancellationToken::new();
        let saver = async {
            // The state as the connections start, beside them: a resume's first request no
            // longer waits for a write to the disk (#1328).
            if let Err(e) = save_state(&ctx, &mut saved, &path, &mut synced, true).await {
                return Some(e);
            }
            loop {
                tokio::select! {
                    () = tokio::time::sleep(interval) => {}
                    () = stop.cancelled() => return None,
                }
                if let Err(e) = save_state(&ctx, &mut saved, &path, &mut synced, false).await {
                    return Some(e);
                }
            }
        };
        let supervisor = supervise(ctx.clone(), first);
        tokio::pin!(saver, supervisor);
        loop {
            tokio::select! {
                r = &mut supervisor => {
                    // The connections stopped: let a save under way finish. Its error, if any,
                    // is the final save's to report (it writes the same file, forced, below).
                    stop.cancel();
                    let _ = saver.as_mut().await;
                    break r;
                }
                e = &mut saver => {
                    // The connections are stopped and waited for, as every stop does (#201).
                    ctx.cancel.cancel();
                    let _ = supervisor.as_mut().await;
                    break Err(e.expect("the saver only stops when told to"));
                }
                // Paused or stopped (#1328): the download says so as its connections close, not
                // once a disk slower than the network has taken what they received and the
                // state (a flush under way, then the last one: over a minute, measured).
                () = ctx.stop.cancelled(), if !told => {
                    told = true;
                    ctx.shared.stopping(&dest);
                }
            }
        }
    };
    match &result {
        // Not resumable on one connection: the state is useless.
        Err(Error::NoRanges) => {
            let _ = std::fs::remove_file(&path);
        }
        // Complete: the final state stays until `finish` has renamed the part file, so a
        // crash in between still resumes (to an immediate rename).
        Ok(()) | Err(_) => save_state(&ctx, &mut saved, &path, &mut synced, true).await?,
    }
    // Said stopped, it stays stopped, even when its last bytes came in meanwhile: the next start
    // finds every byte in, checks and names the file (#1328).
    if told && result.is_ok() {
        return Err(Error::Cancelled);
    }
    result
}

/// While downloading, the part file is flushed (and the state rewritten) only after 1/16 of
/// the file (1-64 MiB) has arrived or this long, at most once per save tick, and always when
/// the connections stop. IDM saves "several times per minute" [IDM-doc].
///
/// A flush holds every write to the file for as long as it runs (NTFS, measured, #361); the
/// connections keep receiving into memory meanwhile (up to `hold_ceiling`), so a flush the memory
/// covers costs the download nothing. What a flush has to write is what still waits in the system's
/// cache: Windows writes it out lazily, so that is about all that came since the last flush, and on
/// a disk slower than the network, all that piled up. Spacing the flushes out by how long the last
/// one took (0.5.1 to 0.5.2) therefore made each one longer than the last: past the first gigabytes
/// a flush took over 10 s and the download froze (#782). So a flush is only started when it should
/// end well before the memory runs out (`Synced::fits`): flushes come as often as the file grows
/// while they stay short, and on a disk that can't keep up they stop, and the system holds the
/// writes to the disk's pace instead, evenly. They start again if the download slows down enough
/// for them to fit.
///
/// What it gives up: after a power cut or a crash the bytes since the last flush are downloaded
/// again: about 2 s of them on a disk that keeps up, everything since it fell behind on one
/// that doesn't. Pausing, stopping and finishing still flush everything, and the saved
/// positions never claim bytes that weren't flushed.
const SYNC_BYTES_MAX: u64 = 64 << 20;
const SYNC_BYTES_MIN: u64 = 1 << 20;
const SYNC_EVERY: Duration = Duration::from_secs(30);
/// What the first progress flush is guessed to write per second before one has been measured: a
/// hard disk's speed, fast enough that an on-time first tick (up to 2 s of a 1 Gbit/s link into
/// `HOLD_MAX`) still runs and measures the real disk, and slow enough that — added to whatever
/// time the start-up state's `fsync` already spent waiting for the disk — a late first flush on a
/// busy disk (#1633, whether 660 MiB filled the cache or ~200 MiB on a slower link still left
/// `HOLD_MAX` free) isn't taken to cost less than the ~5 s backlog still ahead of it.
const FIRST_SYNC_RATE: u64 = 150 << 20;

fn sync_bytes(size: u64) -> u64 {
    (size / 16).clamp(SYNC_BYTES_MIN, SYNC_BYTES_MAX)
}

/// When the part file was last flushed, how many bytes were on disk then, how long it took,
/// and the bytes it caught up with (those written since the flush before it).
struct Synced {
    at: std::time::Instant,
    bytes: u64,
    took: Duration,
    covered: u64,
}

impl Synced {
    /// Is a flush due with `bytes` on disk now, `elapsed` since the last one ended, `room`
    /// left in memory for what arrives meanwhile?
    fn due(&self, bytes: u64, size: u64, elapsed: Duration, room: u64) -> bool {
        let new = bytes.saturating_sub(self.bytes);
        (new >= sync_bytes(size) || elapsed >= SYNC_EVERY) && self.fits(new, elapsed, room)
    }

    /// Whether a flush now, `new` bytes and `elapsed` after the last one, should take at most
    /// three quarters of the time `room` lasts at the pace those bytes came: the connections
    /// then keep receiving through it. With no room (a disk that sets the pace, `flush_room`),
    /// none does: it would stop them for as long as it takes.
    fn fits(&self, new: u64, elapsed: Duration, room: u64) -> bool {
        let lasts = room as f64 * elapsed.as_secs_f64() / new.max(1) as f64;
        room > 0 && self.expected(new).as_secs_f64() <= lasts * 0.75
    }

    /// How long a flush of `new` bytes (written since the last one began) should take: as long
    /// as that one took for each byte it caught up with, or — before any progress flush has
    /// measured the disk (`covered == 0` or `took` zero, #1633) — `new` at `FIRST_SYNC_RATE` plus
    /// whatever time `took` recorded for the start-up state's `fsync` waiting on any work already
    /// in the disk's queue. What waits in the cache is what came since (above), by bytes, not by
    /// time: what the connections kept in memory while the last flush held their writes reaches the
    /// cache all at once when it ends. Counted by the seconds since, a flush right after a long one
    /// was expected to take a seventh of what it did, and stopped the transfer for the rest (on
    /// GitHub's macOS runners: 3 s, 1.4 s of it with the memory full).
    fn expected(&self, new: u64) -> Duration {
        if self.took.is_zero() || self.covered == 0 {
            return self.took + Duration::from_secs_f64(new as f64 / FIRST_SYNC_RATE as f64);
        }
        self.took.mul_f64(new as f64 / self.covered as f64)
    }
}

/// Save the resume state if it is due (`force`: always). `saved` is the state last written; it
/// never claims bytes that weren't flushed (snapshot -> flush -> write).
async fn save_state(
    ctx: &Ctx,
    saved: &mut ResumeState,
    path: &Path,
    synced: &mut Synced,
    force: bool,
) -> Result<(), Error> {
    let segments = ctx.shared.with_planner(|p| p.save());
    let (bytes_from, doubtful) = {
        let v = ctx.vouched.lock().unwrap();
        (v.bytes_from.clone(), v.doubtful)
    };
    // Marks changed for a new address aren't the saved bytes' until those were compared.
    let validators = match doubtful {
        true => saved.validators.clone(),
        false => ctx.validators.lock().unwrap().clone(),
    };
    let target = ctx.target();
    let (final_url, final_get) = (target.url, ctx.opts.post.is_some() && target.post.is_none());
    let meta_changed = validators != saved.validators
        || final_url != saved.final_url
        || final_get != saved.final_get
        || bytes_from != saved.bytes_from
        || target.at_browser_final != saved.at_browser_final;
    let bytes: u64 = segments.iter().map(|s| s.cursor - s.start).sum();
    // Room left in memory for what arrives while the flush holds the writes.
    let ceiling = hold_ceiling(crate::ram::available());
    ctx.shared.ceiling.store(ceiling, Ordering::Relaxed);
    let room = flush_room(ctx, ceiling);
    let due = force || synced.due(bytes, ctx.size, synced.at.elapsed(), room);
    let file = ctx.file.clone();
    let path = path.to_owned();
    let slow = ctx.opts.slow_disk.clone();
    if !due {
        // Between flushes only a new validator or address is written (with segments on disk).
        if meta_changed {
            saved.validators = validators;
            saved.final_url = final_url;
            saved.came_over_https |= ctx.opts.came_over_https();
            saved.final_get = final_get;
            saved.bytes_from = bytes_from;
            saved.at_browser_final = target.at_browser_final;
            let s = saved.clone();
            tokio::task::spawn_blocking(move || match slow {
                Some(disk) => disk.sync(|| s.write(&path)),
                None => s.write(&path),
            })
            .await
            .expect("state writer panicked")?;
        }
        return Ok(());
    }
    if segments == saved.segments && !meta_changed && path.exists() {
        // Nothing new since the last write.
        *synced = Synced {
            at: std::time::Instant::now(),
            bytes,
            took: Duration::ZERO,
            covered: 0,
        };
        return Ok(());
    }
    let mut s = saved.clone();
    s.validators = validators;
    s.final_url = final_url;
    s.came_over_https |= ctx.opts.came_over_https();
    s.final_get = final_get;
    s.bytes_from = bytes_from;
    s.at_browser_final = target.at_browser_final;
    // A save that claims no byte the last one didn't has nothing to flush: the first state of a
    // new download, a resume's new address (a signed link asked again) or validators. A flush
    // waits for all the disk still has to write, and a resume waited for it (#1328).
    if bytes <= saved.downloaded() {
        let began = std::time::Instant::now();
        s.segments = segments;
        let (done, real) = tokio::task::spawn_blocking(move || {
            let write = || s.write(&path).map(|()| s);
            match slow {
                Some(disk) => disk.sync(|| on_real_disk(write)),
                None => (write(), Duration::ZERO),
            }
        })
        .await
        .expect("state writer panicked");
        *saved = done?;
        if synced.covered == 0 {
            synced.took = synced.took.max(began.elapsed().saturating_sub(real));
        }
        return Ok(());
    }
    // Tests' slow disk (its extra flush time not for the forced saves at the start and the end).
    let began = std::time::Instant::now();
    // The connections may fill up to the ceiling while the flush holds their writes.
    let _flushing = Flushing::start(&ctx.shared.flushing);
    let (done, real) = tokio::task::spawn_blocking(move || {
        let save = || s.save(&path, segments, &file).map(|()| s);
        match slow {
            Some(disk) => disk.flush(!force, || on_real_disk(save)),
            None => (save(), Duration::ZERO),
        }
    })
    .await
    .expect("state writer panicked");
    *saved = done?;
    *synced = Synced {
        at: std::time::Instant::now(),
        bytes,
        took: forced_gap(force, began.elapsed().saturating_sub(real)),
        covered: bytes.saturating_sub(synced.bytes),
    };
    Ok(())
}

/// The room in memory a flush now would have for what arrives while it holds the writes:
/// what the ceiling leaves of what the connections hold, or none while the disk sets the pace
/// (a connection stood still for it since the last tick, or within `LINK_WINDOW`). The writes
/// then wait for the disk with little in memory, and a flush would stop the transfer for as long
/// as it takes: with `HOLD_MAX` held all the time (before #2449), a full memory said so.
fn flush_room(ctx: &Ctx, ceiling: u64) -> u64 {
    let lately = ctx.opts.save_interval.max(LINK_WINDOW);
    let paced = ctx
        .shared
        .disk_held
        .lock()
        .unwrap()
        .is_some_and(|t| t.elapsed() < lately);
    if paced {
        return 0;
    }
    ceiling.saturating_sub(ctx.shared.held.load(Ordering::Relaxed))
}

/// `Shared::flushing` for as long as this lives.
struct Flushing<'a>(&'a std::sync::atomic::AtomicBool);

impl<'a> Flushing<'a> {
    fn start(flag: &'a std::sync::atomic::AtomicBool) -> Self {
        flag.store(true, Ordering::Relaxed);
        Flushing(flag)
    }
}

impl Drop for Flushing<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// The flush time the next flush is judged by. A forced save says nothing of the next one: the
/// last runs once the connections have stopped, and the first as they start, before they have
/// written much (it usually claims nothing and flushes nothing); the first one, which also paid
/// for creating the part file, once delayed the first save of progress past the end of a short
/// download (#518).
fn forced_gap(force: bool, took: Duration) -> Duration {
    if force { Duration::ZERO } else { took }
}

/// Under the tests' disk model (`Options::slow_disk`): `op`, a real write or flush the model has
/// let through, and how long the machine's own disk took for it. The engine's disk timings leave
/// that time out, as the model's flush leaves out the real one (#1626): the model is the disk
/// the test sets, and a CI runner's own disk, busy with the other tests' gigabytes, is not. A
/// start-up `fsync` that waited seconds on it made no progress flush ever look short enough,
/// and a write it held 50 ms said the disk set the pace (`flush_room`): the slow-flush test then
/// saw no flush at all. Without the model every second counts (the disk is the real one).
fn on_real_disk<T>(op: impl FnOnce() -> T) -> (T, Duration) {
    let began = std::time::Instant::now();
    let done = op();
    (done, began.elapsed())
}

/// A refusal of the address asked for that the browser's own download got past (#630): any
/// status but the file's. A one-time link the browser already spent answers whatever its site
/// chose: 404 or 410 (forgotten, gone), 401 or 403 (a token bound to the browser's session),
/// 412 (FileHippo's answer to whatever isn't a browser), 400, 500, a status of its own
/// (an ebook site's 517, #2358), or "busy" (429, 503) forever. Where the browser's download ended
/// is asked once then; when that is refused too, the link's own answer stands. A site's bot
/// check stays the site's call (#376).
fn link_refused(e: &Error) -> bool {
    matches!(e, Error::Status(_) | Error::Throttled(..))
        // The site's page where the browser got the file (#701): its link spent, or bound to
        // the browser's visit. So is an answer far smaller than the browser's file (#1460).
        || matches!(e, Error::GotWebPage | Error::NotTheFile { .. })
        // A bot check on the link while the browser's download ended where there is none
        // (#2614: Moddb's mirror address behind Cloudflare, its file on a CDN without it).
        || matches!(e, Error::BotCheck)
}

tokio::task_local! {
    /// The host that answered a first request with a plain 403 (or a 401 without a login sent,
    /// #2591), and its address that did (#1660): set by `get`, read by `FirstAsk::at` around it.
    static FORBIDDEN_BY: std::cell::Cell<Option<Refuser>>;
}

/// Who refused a request with a plain 403 (or a 401 to a request without a login, #2591): the
/// host, and its address that answered.
type Refuser = (String, std::net::IpAddr);

fn family_name(v4: bool) -> &'static str {
    if v4 { "IPv4" } else { "IPv6" }
}

/// #1660: a host a download asks over its other IP family, after it refused a request with a
/// plain 403. Some file hosts sign a link for the address that loaded its page, and a browser
/// that loaded it over IPv4 leaves a link MDM's IPv6 connection is refused with (or the other
/// way round): a fresh link that looks expired.
///
/// The choice is the download's own (`Options::family`), never the process's: another download
/// of the same host, running or to come, keeps the family its own link works over, and meets
/// its own 403 if it has one. [`FamilySwitch::begin`] gives the options to ask once more with,
/// through a new client (no kept-alive socket of the refused family), once, without the
/// retries of a temporary failure. When that is answered, [`FamilySwitch::keep`] makes the
/// download's options keep the host to that family (every client it makes from then on, its
/// resume state for a later run) and [`FamilySwitch::said`] goes to its log; otherwise nothing
/// was changed and the 403 goes on as it did.
#[derive(Clone, Debug)]
struct FamilySwitch {
    host: String,
    v4: bool,
}

impl FamilySwitch {
    /// Begun when the host has an address of the other family that the chosen adapter reaches
    /// and the refusal came from the host itself (never through a proxy, whose address the host
    /// sees: `dns::other_family`): with `opts` kept to that family. Otherwise what the log
    /// should say of it, if anything: an adapter that can't reach the other family.
    fn begin(
        opts: &Options,
        by: Option<Refuser>,
    ) -> Result<(FamilySwitch, Options), Option<String>> {
        let Some((host, by)) = by else {
            return Err(None);
        };
        // Once per host and download: one already kept to a family was switched before.
        if opts.family_of(&host).is_some() {
            return Err(None);
        }
        let v4 = !by.is_ipv4();
        match dns::other_family(&host, by, &opts.route) {
            dns::OtherFamily::Has => {
                let switch = FamilySwitch { host, v4 };
                let mut kept = opts.clone();
                switch.keep(&mut kept);
                Ok((switch, kept))
            }
            dns::OtherFamily::Unreachable(adapter) => Err(Some(format!(
                "{host} refused over {}; its {} addresses can't be reached through {adapter}",
                family_name(!v4),
                family_name(v4),
            ))),
            dns::OtherFamily::No => Err(None),
        }
    }

    fn keep(&self, opts: &mut Options) {
        opts.keep_family(&self.host, self.v4);
    }

    fn said(&self) -> String {
        format!(
            "{} refused over {}, downloading over {}",
            self.host,
            family_name(!self.v4),
            family_name(self.v4)
        )
    }
}

impl Options {
    /// Keeps `host` to one IP family for this download (IPv4 when `v4`; `Options::family`).
    fn keep_family(&mut self, host: &str, v4: bool) {
        self.family.retain(|(h, _)| !h.eq_ignore_ascii_case(host));
        self.family.push((host.to_ascii_lowercase(), v4));
    }

    /// The IP family this download keeps `host` to, if any (IPv4 when true).
    fn family_of(&self, host: &str) -> Option<bool> {
        let kept = self
            .family
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(host));
        kept.map(|(_, v4)| *v4)
    }
}

/// `asking` (a `get`), with who refused it with a plain 403, if someone did.
async fn noting_refuser<T>(asking: impl Future<Output = T>) -> (T, Option<Refuser>) {
    FORBIDDEN_BY
        .scope(Default::default(), async {
            let got = asking.await;
            (got, FORBIDDEN_BY.with(|c| c.take()))
        })
        .await
}

/// What asking over the other IP family came to ([`FamilySwitch`]).
enum OtherFamilyAsk {
    /// Answered: the client and answer to go on with, and the switch to keep.
    Answered(Box<(Client, (Response, HeaderMap, Duration), FamilySwitch)>),
    /// Not asked, or not answered: the 403 stands. With what the log says of it, if anything.
    No(Option<String>),
}

/// #1660: `get` once more over the other IP family, after `by` refused it with 403
/// ([`FamilySwitch`]): one request with a new client, never retried.
#[allow(clippy::too_many_arguments)]
async fn get_over_other_family(
    opts: &Options,
    url: &Url,
    headers: &HeaderMap,
    as_get: &AsGet,
    seen: &Arc<crate::server::ServerSeen>,
    expects: bool,
    by: Option<Refuser>,
    cancel: &CancellationToken,
) -> Result<OtherFamilyAsk, Error> {
    let (switch, kept) = match FamilySwitch::begin(opts, by) {
        Ok(begun) => begun,
        Err(said) => return Ok(OtherFamilyAsk::No(said)),
    };
    let again = match client(&kept, url, as_get, seen) {
        Ok(client) => {
            let (url, headers) = (url.clone(), headers.clone());
            let (post, agent) = (kept.post.as_ref(), kept.site_agent());
            cancellable(
                cancel,
                get(
                    &client,
                    url,
                    headers,
                    post,
                    agent,
                    expects,
                    kept.cookie_jar.as_deref(),
                    cancel,
                ),
            )
            .await
            .map(|answer| (client, answer))
        }
        Err(e) => Err(e),
    };
    match again {
        Ok((client, answer)) => Ok(OtherFamilyAsk::Answered(Box::new((client, answer, switch)))),
        Err(e @ (Error::Cancelled | Error::Adapter(_))) => Err(e),
        Err(_) => Ok(OtherFamilyAsk::No(None)),
    }
}

/// A look's request (`probe_kept`), for asking it over the other IP family.
struct Look<'a> {
    url: &'a Url,
    headers: &'a HeaderMap,
    as_get: &'a AsGet,
    seen: &'a Arc<crate::server::ServerSeen>,
    expects: bool,
}

impl Look<'_> {
    /// `asked` (through `client`, with `opts`), or when it is a 403 (or a 401 without a login,
    /// #2591) the other family answers, that answer with its client; the switch is noted in
    /// `family` for the download.
    async fn over_other_family(
        &self,
        opts: &Options,
        client: Client,
        asked: Result<(Response, HeaderMap, Duration), Error>,
        by: Option<Refuser>,
        family: &mut Option<FamilySwitch>,
    ) -> Result<(Client, Result<(Response, HeaderMap, Duration), Error>), Error> {
        let Err(e) = asked else {
            return Ok((client, asked));
        };
        if !family_refused(&e) {
            return Ok((client, Err(e)));
        }
        let cancel = CancellationToken::new();
        let (url, headers, expects) = (self.url, self.headers, self.expects);
        match get_over_other_family(
            opts,
            url,
            headers,
            self.as_get,
            self.seen,
            expects,
            by,
            &cancel,
        )
        .await?
        {
            OtherFamilyAsk::Answered(answered) => {
                let (client, answer, switch) = *answered;
                *family = Some(switch);
                Ok((client, Ok(answer)))
            }
            OtherFamilyAsk::No(_) => Ok((client, Err(e))),
        }
    }
}

/// What a download's first request needs besides its address, headers and options.
struct FirstAsk<'a> {
    /// The download's options as given, when it asks under a remembered own name instead.
    given: Option<&'a Options>,
    as_get: &'a AsGet,
    seen: &'a Arc<crate::server::ServerSeen>,
    expects: bool,
    /// The link is a service's (`unlock_origin`): MDM's own name isn't tried there.
    unlocked: bool,
    shared: &'a Shared,
    cancel: &'a CancellationToken,
}

/// A first request's client, its answer (or why not) and whether it went as MDM (#372).
type FirstAnswer = (
    Client,
    Result<((Response, HeaderMap), Duration), Error>,
    bool,
);

impl FirstAsk<'_> {
    /// `first_get` at `url` with its client; asked once more as MDM when the browser's
    /// User-Agent is refused (#372, `opts` then goes on as MDM: the third value says so).
    async fn at(
        &self,
        opts: &mut Options,
        url: &Url,
        headers: &HeaderMap,
    ) -> Result<FirstAnswer, Error> {
        let (shared, cancel, expects) = (self.shared, self.cancel, self.expects);
        let mut client0 = client(opts, url, self.as_get, self.seen)?;
        let own = match self.unlocked {
            true => None,
            false => {
                let speaks_own = opts.own_agent.as_deref() == Some(opts.user_agent.as_str());
                let given = self.given.filter(|_| speaks_own);
                let (as_get, seen) = (self.as_get, self.seen);
                OwnName::new(opts, given, url, headers, as_get, seen, Some(shared))?
            }
        };
        let (first, by) = noting_refuser(first_get(
            &client0,
            url,
            headers,
            opts,
            expects,
            shared,
            cancel,
            own.as_ref(),
        ))
        .await;
        // #3470: the rest of the download goes under the name that was answered.
        if let Some(through) = own.and_then(OwnName::through) {
            (*opts, client0) = through;
        }
        // #1660: a 403 may be the link's signature refusing this IP family; the other one is
        // asked first, since it changes nothing else about the download (its User-Agent stays).
        let (client0, first) = self
            .over_other_family(opts, url, headers, client0, first, by)
            .await?;
        match first {
            Err(e) if agent_refused(&e) && opts.agent_fallback.is_some() => {
                // #372: the rest of the download goes as MDM too.
                opts.user_agent = opts.agent_fallback.take().unwrap_or_default();
                shared.event(
                    "The server refused the browser's User-Agent; asking as Mister Download Manager",
                );
                let client1 = client(opts, url, self.as_get, self.seen)?;
                let (first, by) = noting_refuser(first_get(
                    &client1, url, headers, opts, expects, shared, cancel, None,
                ))
                .await;
                // Refused so again: a site that refuses the browser's User-Agent and this
                // family at once is asked as MDM over the other family too.
                let (client1, first) = self
                    .over_other_family(opts, url, headers, client1, first, by)
                    .await?;
                Ok((client1, first, true))
            }
            first => Ok((client0, first, false)),
        }
    }

    /// `first` (asked through `client`), or when it is a plain 403 (or a 401 without a login,
    /// #2591) that the other IP family answers (#1660, [`FamilySwitch`]), that answer with its
    /// client: `opts` then keeps the host to that family, and the log says so.
    async fn over_other_family(
        &self,
        opts: &mut Options,
        url: &Url,
        headers: &HeaderMap,
        client: Client,
        first: Result<((Response, HeaderMap), Duration), Error>,
        by: Option<Refuser>,
    ) -> Result<(Client, Result<((Response, HeaderMap), Duration), Error>), Error> {
        let Err(e) = first else {
            return Ok((client, first));
        };
        if !family_refused(&e) {
            return Ok((client, Err(e)));
        }
        let (as_get, seen, expects) = (self.as_get, self.seen, self.expects);
        match get_over_other_family(opts, url, headers, as_get, seen, expects, by, self.cancel)
            .await?
        {
            OtherFamilyAsk::Answered(answered) => {
                let (client, (resp, headers, took), switch) = *answered;
                switch.keep(opts);
                self.shared.event(switch.said());
                // As `first_get` checks its answer (#1460).
                let sized = answer_size(resp.status(), resp.headers(), resp.content_length());
                let checked = sized.map_or(Ok(()), |s| not_the_file(opts.expected_size, s));
                Ok((client, checked.map(|()| ((resp, headers), took))))
            }
            OtherFamilyAsk::No(said) => {
                if let Some(said) = said {
                    self.shared.event(said);
                }
                Ok((client, Err(e)))
            }
        }
    }

    /// #1422: the first request once more, after the site's bot check refused the download's
    /// User-Agent and the browser-like connection too (`refused`, the error told if this fails
    /// as well): on MDM's own connection under `own` (`Options::own_agent`), at the same address
    /// with the same headers (cookies, Referer, range), once. With the answer, the options and
    /// client the download goes on with; the site is remembered for the session.
    async fn as_own(
        &self,
        opts: &Options,
        own: String,
        url: &Url,
        headers: &HeaderMap,
        refused: Error,
    ) -> Result<(Options, Client, ((Response, HeaderMap), Duration)), Error> {
        let (shared, cancel) = (self.shared, self.cancel);
        let host = url.host_str().unwrap_or("?");
        shared.event(format!(
            "{host}: refused the way a browser connects too; asking once more as Mister \
             Download Manager itself ({own})"
        ));
        let opts = speaking_own(opts, own);
        let client = client(&opts, url, self.as_get, self.seen)?;
        match first_get(
            &client,
            url,
            headers,
            &opts,
            self.expects,
            shared,
            cancel,
            None,
        )
        .await
        {
            Ok(answer) => {
                crate::agent::remember_own(url);
                shared.event(format!(
                    "{host}: let Mister Download Manager through under its own name; \
                     downloading so (remembered for this session)"
                ));
                Ok((opts, client, answer))
            }
            Err(e @ (Error::Cancelled | Error::Adapter(_))) => Err(e),
            Err(e) => {
                shared.event(format!("{host}, asked as Mister Download Manager: {e}"));
                Err(refused)
            }
        }
    }
}

/// A refusal the other IP family may not get (#1660): a plain 403, or a 401 to a request that
/// sent no login (#2591; `get` notes who refused only then, so a login's 401 is never asked
/// again: its prompt comes as before).
fn family_refused(e: &Error) -> bool {
    matches!(e, Error::Status(s) if matches!(s.as_u16(), 401 | 403))
}

/// A plain 403, which a browser's User-Agent may have brought on (#372). A site's bot check
/// isn't asked again as MDM: it gets one try the way a browser connects (`browser_first`).
fn agent_refused(e: &Error) -> bool {
    matches!(e, Error::Status(s) if s.as_u16() == 403)
}

/// A first answer that refuses MDM's connection for not being a browser's (#668): the site's bot
/// check (`Error::BotCheck`, Cloudflare's), or 412 Precondition Failed, which MDM's first
/// request, sent without any precondition (no `If-…` header), can only get as such a refusal
/// (FileHippo's, #630).
fn refused_as_a_program(e: &Error) -> bool {
    matches!(e, Error::BotCheck) || matches!(e, Error::Status(s) if s.as_u16() == 412)
}

/// The server took the request and closed the connection without any answer (#3470): not a
/// connection that never opened, a silence, or a body cut short.
fn cut_off(e: &Error) -> bool {
    use crate::fault::{HttpWhat, http_failure};
    let Error::Http(h) = e else {
        return false;
    };
    let failure = http_failure(h);
    h.is_request()
        && !h.is_connect()
        && (matches!(failure.what, HttpWhat::Lost | HttpWhat::Reset)
            // hyper's own words (not translated) for a connection closed in good order.
            || failure.cause.as_deref() == Some("connection closed before message completed"))
}

/// The piece a server that serves its file only in bounded ranges is asked for at a time
/// (#2996): as large as yt-dlp's usual `http_chunk_size`, well below the sizes such servers
/// refuse (Bilibili's Akamai mirrors took 50 MB and refused 200 MB).
pub const PIECE_CAP: u64 = 10 << 20;

/// A first request whose refusal a bounded range may get past (#2996): a 403 (the site's own
/// or its edge's bot-check page) to a GET that asked for the whole file, not in pieces already,
/// at a direct link a helper gave (`unlocked`: yt-dlp's for a video's stream, a service's). Such
/// a link gets no other second try (the browser-like connection, other headers), and media
/// servers are where files come in pieces only. A link of the site's own goes on to those tries
/// as before.
fn in_pieces_may_help(e: &Error, opts: &Options, asked: &HeaderMap, unlocked: bool) -> bool {
    unlocked
        && (matches!(e, Error::BotCheck)
            || matches!(e, Error::Status(s) if *s == StatusCode::FORBIDDEN))
        && opts.cap().is_none()
        && opts.post.is_none()
        && !asked.contains_key(header::RANGE)
}

/// The User-Agent a download may name itself with at a site whose bot check refused it
/// (#1422, `Options::own_agent`): never in place of one the request's own headers carry (the
/// caller's choice), nor when it is the download's already.
fn own_agent(opts: &Options, headers: &HeaderMap) -> Option<String> {
    opts.own_agent
        .clone()
        .filter(|own| *own != opts.user_agent && !headers.contains_key(header::USER_AGENT))
}

/// `opts` speaking under MDM's own name `own` (#1422): no other User-Agent is tried after it.
fn speaking_own(opts: &Options, own: String) -> Options {
    let mut opts = opts.clone();
    opts.speak_as(own);
    opts.agent_fallback = None;
    opts
}

/// #668: the first request once more, after the site refused MDM's own connection as a
/// program's (`refused_as_a_program`, its error `refused`): through the browser-like connection
/// (`crate::browserlike`), at the same address with the same headers, once, its answer checked
/// as the first one is. When that fails too, `refused` is what is told (the error users know,
/// with its way out: the browser), the reason in the event log. With the answer, the connection
/// the download goes on with.
async fn browser_first(
    opts: &Options,
    url: &Url,
    headers: &HeaderMap,
    refused: Error,
    expects: bool,
    shared: &Shared,
    cancel: &CancellationToken,
) -> Result<
    (
        Arc<crate::browserlike::Browser>,
        Head,
        Body,
        HeaderMap,
        Duration,
        Option<FamilySwitch>,
    ),
    Error,
> {
    if !crate::browserlike::AVAILABLE {
        return Err(refused);
    }
    let host = url.host_str().unwrap_or("?");
    shared.event(format!(
        "{host}: {refused}; asking once more the way a browser connects"
    ));
    let (b, asked, switch) = match browser_ask(opts, url, headers, expects, cancel).await {
        Ok(got) => got,
        Err(e @ (Error::Cancelled | Error::Adapter(_))) => return Err(e),
        Err(e) => {
            shared.event(format!("{host}, asked the way a browser connects: {e}"));
            return Err(refused);
        }
    };
    let (head, body, headers, took) = asked;
    if let Some(switch) = &switch {
        shared.event(switch.said());
    }
    shared.event(format!(
        "{host}: the browser-like connection got through; downloading on it"
    ));
    Ok((b, head, body, headers, took, switch))
}

/// A first request and its answer through the browser-like connection.
type BrowserAnswer = (
    Arc<crate::browserlike::Browser>,
    (Head, Body, HeaderMap, Duration),
    Option<FamilySwitch>,
);

/// #1778: the first request the way a browser connects at once, when a site rule asks for it
/// (`Options::browser_first`), with its answer (the file's: `check_first`). None when it isn't
/// asked for, can't be (a build without it, a form's POST) or didn't get the file: the request
/// then goes on MDM's own connection as any other, the reason told to `event`.
async fn browser_at_once(
    opts: &Options,
    url: &Url,
    headers: &HeaderMap,
    expects: bool,
    event: impl Fn(String),
    cancel: &CancellationToken,
) -> Result<Option<BrowserAnswer>, Error> {
    if !opts.browser_first || !crate::browserlike::AVAILABLE || opts.post.is_some() {
        return Ok(None);
    }
    let host = url.host_str().unwrap_or("?");
    match browser_ask(opts, url, headers, expects, cancel).await {
        Ok(got) => {
            event(format!(
                "{host}: asked the way a browser connects from the start, as its site rule says"
            ));
            if let Some(switch) = &got.2 {
                event(switch.said());
            }
            Ok(Some(got))
        }
        Err(e @ (Error::Cancelled | Error::Adapter(_))) => Err(e),
        Err(e) => {
            event(format!(
                "{host}, asked the way a browser connects as its site rule says: {e}; asking on                  Mister Download Manager's own connection"
            ));
            Ok(None)
        }
    }
}

/// The browser-like connection for `url`, and its answer to the first request (`browser_first`,
/// `probe_kept`): the file's, or why not.
async fn browser_ask(
    opts: &Options,
    url: &Url,
    headers: &HeaderMap,
    expects: bool,
    cancel: &CancellationToken,
) -> Result<
    (
        Arc<crate::browserlike::Browser>,
        (Head, Body, HeaderMap, Duration),
        Option<FamilySwitch>,
    ),
    Error,
> {
    let b = Arc::new(crate::browserlike::Browser::new(opts, url, headers)?);
    let asked = std::time::Instant::now();
    let (head, body, with) = b.get(url.clone(), headers.clone(), false, cancel).await?;
    let took = asked.elapsed();
    // #1660: past the bot check, the link's own 403 may be this IP family's: asked once over
    // the other one, on a browser-like connection of its own.
    let by = (head.status == StatusCode::FORBIDDEN && !is_bot_check(head.status, &head.headers))
        .then(|| Some((head.url.host_str()?.to_owned(), head.from?.ip())))
        .flatten();
    if let Ok((switch, kept)) = FamilySwitch::begin(opts, by) {
        drop(body);
        let b = Arc::new(crate::browserlike::Browser::new(&kept, url, headers)?);
        let asked = std::time::Instant::now();
        let again = match b.get(url.clone(), headers.clone(), false, cancel).await {
            Ok((head, body, with)) => crate::browserlike::check_first(&head, expects)
                .map(|()| (head, body, with, asked.elapsed())),
            Err(e) => Err(e),
        };
        return match again {
            Ok(answer) => Ok((b, answer, Some(switch))),
            Err(e @ (Error::Cancelled | Error::Adapter(_))) => Err(e),
            // The 403 stands, as `check_first` tells it.
            Err(_) => Err(Error::Status(head.status)),
        };
    }
    crate::browserlike::check_first(&head, expects)?;
    Ok((b, (head, body, with, took), None))
}

/// A plain `GET` (no Range), or a POST of `post`, that must answer 200 or 206. A GET follows
/// the HTTP redirects (the client's policy) and then the redirects a page makes itself (#28):
/// a download site's "your download starts in a moment" page, sent with a `Refresh` header or a
/// `<meta http-equiv="refresh">`, leads on to the file as it does in a browser (`refresh_target`,
/// `meta_refresh`). Its wait, up to `PAGE_WAIT`, is kept, and the cookies it sets go on to its
/// own host. A page that leads on only with a script isn't followed: it stays the answer.
///
/// A site whose links aren't the file's address (`sites`, #34: Google Drive) is asked its own
/// way: its link goes to the file's address first, its pages say where to go next or why it
/// refuses (`Error::Refused`), and a page of its where the file was expected is an error, never
/// the file. So is any web page when the download `expects` another kind of file (#533,
/// `expects_other_file`): a server's refusal, a sign-in wall. A small answer without a type is
/// looked into then, and asked for again if it isn't a page.
///
/// With the answer, `headers` as the download goes on with them at the address it ended at:
/// credentials scoped to it (`scoped_headers`), the pages' cookies added; and how long the last
/// request took to answer (a page's wait and its own request not counted: the time to first byte).
#[allow(clippy::too_many_arguments)]
async fn get(
    client: &Client,
    url: Url,
    headers: HeaderMap,
    post: Option<&Bytes>,
    site_agent: bool,
    expects: bool,
    jar: Option<&crate::cookies::CookieJar>,
    cancel: &CancellationToken,
) -> Result<(Response, HeaderMap, Duration), Error> {
    let (mut url, mut headers) = (url, headers);
    // #2591: a 401 is a refusal the other IP family may not get only when no login was sent.
    let with_login = dress(client.rules.as_ref(), &url, &headers, None, false)
        .0
        .contains_key(header::AUTHORIZATION)
        || !url.username().is_empty()
        || url.password().is_some();
    // A site's link is asked at its file's address (a Drive link: Drive's file host), the same
    // party, so the user's cookies go too. A form's POST goes where it was given.
    if post.is_none() {
        if let Some(r) = sites::not_a_file(&url) {
            return Err(Error::Refused(r));
        }
        if let Some(next) = sites::rewrite(&url) {
            headers = scoped_headers(&headers, &url, &next);
            url = next;
        }
        // A WeTransfer link (#2706): its API gives the file's address.
        if let Some(transfer) = sites::wetransfer::transfer(&url) {
            let next =
                wetransfer_file(client, &url, &transfer, &headers, site_agent, jar, cancel).await?;
            headers = scoped_headers(&headers, &url, &next);
            url = next;
        }
        // A game's page on itch.io (#2730): its button gives the file's address.
        if let Some(file) = sites::itch::file_of(&url) {
            let next = itch_file(client, &url, file, &headers, site_agent, jar, cancel).await?;
            headers = scoped_headers(&headers, &url, &next);
            url = next;
        }
    }
    // After a page's redirect, a page read but leading nowhere is asked for again, as is.
    let mut hops = 0;
    // A site's refusal while it is looked at once more (`sites::second_look`), with the address
    // that refused; and whether that look was taken.
    let mut held: Option<(Refusal, Url)> = None;
    let mut looked = false;
    // Redirects between a site's own hosts followed here (`get_policy`).
    let mut party_hops = 0;
    // A site's form to post with the next request only (`PageSays::Form`: LuluStream's), and how
    // many times one was: a site that answers with its form again didn't take it this time
    // (LuluStream's "Security error", about a post in three), and it is posted once more after a
    // pause (`form_repost_pause`), up to `MAX_FORM_POSTS`; those posts don't count as a page's
    // redirects.
    let mut form: Option<Bytes> = None;
    let mut posts = 0;
    loop {
        let req = match form.take() {
            Some(body) => build(client, url.clone(), Some(&body), &headers, site_agent, jar)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded"),
            None => build(client, url.clone(), post, &headers, site_agent, jar),
        };
        let asked = std::time::Instant::now();
        let resp = cancellable(cancel, async { Ok(req.send().await?) }).await?;
        let took = asked.elapsed();
        let from = resp.url().clone();
        // A redirect between a site's own hosts, which the client leaves (`get_policy`): followed
        // here, the user's credentials and the cookies it sets going on.
        if post.is_none()
            && resp.status().is_redirection()
            && party_hops < MAX_REDIRECTS
            && let Some(next) = header_str(resp.headers(), header::LOCATION)
                .and_then(|l| from.join(l).ok())
                .filter(|next| sites::same_party(&from, next))
        {
            headers = scoped_headers(&scoped_headers(&headers, &url, &from), &from, &next);
            if !(from.scheme() == "https" && next.scheme() != "https") {
                add_cookies(&mut headers, &set_cookies(resp.headers()));
            }
            url = next;
            party_hops += 1;
            continue;
        }
        // The second look stands only if it leads to the file another way (a Google Doc's
        // editor, whose export follows below); otherwise the refusal was the answer.
        if let Some((refusal, refused_at)) = held.take() {
            let other_way = resp.status() == StatusCode::OK
                && is_web_page(resp.headers())
                && sites::rewrite(&from).is_some_and(|n| n != refused_at);
            if !other_way {
                return Err(Error::Refused(refusal));
            }
        }
        if let Some(r) = sites::refused(&url, &from, resp.status().as_u16()) {
            return Err(Error::Refused(r));
        }
        match resp.status() {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => {}
            s if s == StatusCode::TOO_MANY_REQUESTS || s == StatusCode::SERVICE_UNAVAILABLE => {
                return Err(Error::Throttled(s, retry_after(resp.headers())));
            }
            s if is_bot_check(s, resp.headers()) => return Err(Error::BotCheck),
            s => {
                let unbound = s == StatusCode::UNAUTHORIZED && !with_login;
                if (s == StatusCode::FORBIDDEN || unbound)
                    && let (Some(host), Some(by)) = (from.host_str(), resp.remote_addr())
                {
                    // #1660: who refused, for a first request that may ask the other IP family.
                    // A 401 too when no login was sent (#2591): a share link's token bound to
                    // the address that asked for it, as a signed link's 403 is.
                    let _ = FORBIDDEN_BY.try_with(|c| c.set(Some((host.to_owned(), by.ip()))));
                }
                return Err(Error::Status(s));
            }
        }
        // Where the HTTP redirects ended: the headers' credentials follow as reqwest's did.
        headers = scoped_headers(&headers, &url, &from);
        // A site's page, without a file name, where its file was expected: the site talking
        // (a page it changed, a wall), never the file. A form's answer too (#2461): a form
        // posted again after its token was spent answers with its page.
        let site_page = resp.status() == StatusCode::OK
            && is_web_page(resp.headers())
            && !named(resp.headers())
            && (sites::expects_file(&from) || expects);
        // No type said where another kind of file is expected (#533): small, it is looked into.
        let untyped = post.is_none()
            && expects
            && hops < MAX_PAGE_REDIRECTS
            && resp.status() == StatusCode::OK
            && !resp.headers().contains_key(header::CONTENT_TYPE)
            && !named(resp.headers())
            && resp.content_length().is_none_or(|n| n <= PAGE_PEEK as u64);
        // A form is never posted again, and a page's own redirects end somewhere.
        if post.is_some() || resp.status() != StatusCode::OK || hops >= MAX_PAGE_REDIRECTS {
            if site_page {
                return Err(Error::GotWebPage);
            }
            return Ok((resp, headers, took));
        }
        let cookies = set_cookies(resp.headers());
        let refresh =
            header_text(resp.headers(), header::REFRESH).and_then(|v| refresh_target(&v, &from));
        // A site's link reached through redirects (a short link to a Drive file; a Google Doc's
        // editor after Drive's `open?id=`): its file's address.
        let site_link = is_web_page(resp.headers())
            .then(|| sites::rewrite(&from))
            .flatten();
        // A WeTransfer transfer's page reached through redirects (a `we.tl` short link, #2706).
        let transfer = is_web_page(resp.headers())
            .then(|| sites::wetransfer::transfer(&from))
            .flatten();
        let (wait, next) = if let Some(next) = refresh {
            next
        } else if let Some(next) = site_link {
            (Duration::ZERO, next)
        } else if let Some(transfer) = transfer {
            drop(resp);
            let next = wetransfer_file(client, &from, &transfer, &headers, site_agent, jar, cancel)
                .await?;
            (Duration::ZERO, next)
        } else if (is_web_page(resp.headers()) || untyped)
            // A web page small enough to look into (larger ones aren't waiting pages).
            && resp.content_length().is_none_or(|n| n <= PAGE_PEEK as u64)
        {
            let page = read_up_to(resp, PAGE_PEEK, cancel).await?;
            // Without a type and not a page: the file, asked for again as is.
            let site_page = site_page || (untyped && sniffs_as_html(&page));
            if untyped && !site_page {
                add_cookies(&mut headers, &cookies);
                url = from;
                hops = MAX_PAGE_REDIRECTS;
                continue;
            }
            match sites::read_page(&from, &page) {
                PageSays::Next(next) => (Duration::ZERO, next),
                // Posted, its answer read as a page (the file's link, a refusal, the form again).
                PageSays::Form { action, body } if posts < MAX_FORM_POSTS => {
                    if posts > 0 {
                        // The form again: posted once more, not a page's redirect.
                        hops -= 1;
                    }
                    // A form's first post goes at once; a repost waits first, below.
                    let pause = form_repost_pause(posts);
                    posts += 1;
                    form = Some(Bytes::from(body));
                    (pause, action)
                }
                PageSays::TimedForm { action, body, wait } if posts < MAX_FORM_POSTS => {
                    if posts > 0 {
                        hops -= 1;
                    }
                    let pause = form_repost_pause(posts).max(wait.min(Duration::from_secs(65)));
                    posts += 1;
                    form = Some(Bytes::from(body));
                    if !pause.is_zero() {
                        cancellable(cancel, async {
                            tokio::time::sleep(pause).await;
                            Ok(())
                        })
                        .await?;
                    }
                    (Duration::ZERO, action)
                }
                // Still the form after its last post: the site didn't take it this time, said in
                // its name where it has one (`sites::form_refused`).
                PageSays::Form { .. } | PageSays::TimedForm { .. } => {
                    return Err(
                        sites::form_refused(&from).map_or(Error::GotWebPage, Error::Refused)
                    );
                }
                PageSays::Refused(r) => match sites::second_look(&from).filter(|_| !looked) {
                    Some(look) => {
                        looked = true;
                        held = Some((r, from.clone()));
                        (Duration::ZERO, look)
                    }
                    None => return Err(Error::Refused(r)),
                },
                PageSays::Nothing => match meta_refresh(&page, &from) {
                    Some(next) => next,
                    None if site_page => return Err(Error::GotWebPage),
                    // Just a page: asked for again, as its body went into looking.
                    None => {
                        add_cookies(&mut headers, &cookies);
                        url = from;
                        hops = MAX_PAGE_REDIRECTS;
                        continue;
                    }
                },
            }
        } else if site_page {
            return Err(Error::GotWebPage);
        } else {
            return Ok((resp, headers, took));
        };
        if !wait.is_zero() {
            cancellable(cancel, async {
                tokio::time::sleep(wait.min(PAGE_WAIT)).await;
                Ok(())
            })
            .await?;
        }
        headers = scoped_headers(&headers, &from, &next);
        // Its own host's (or its site's, `sites::same_party`), and never from https down to http
        // (as the user's own cookies).
        if (next.host_str() == from.host_str() || sites::same_party(&from, &next))
            && !(from.scheme() == "https" && next.scheme() != "https")
        {
            add_cookies(&mut headers, &cookies);
        }
        url = next;
        hops += 1;
    }
}

/// The file's address for a WeTransfer transfer's `link` (#2706, `sites::wetransfer`): asked of
/// WeTransfer's API on the link's own site, with the download's headers there (the browser's
/// cookies for it) and the browser's tokens for this transfer the link carries.
#[allow(clippy::too_many_arguments)]
async fn wetransfer_file(
    client: &Client,
    link: &Url,
    transfer: &sites::wetransfer::Transfer,
    headers: &HeaderMap,
    site_agent: bool,
    jar: Option<&crate::cookies::CookieJar>,
    cancel: &CancellationToken,
) -> Result<Url, Error> {
    use sites::wetransfer::{Answer, SITE, prepare_request, read_answer, read_prepared, request};
    let refused = || {
        Error::Refused(Refusal::NeedsBrowser {
            site: SITE.to_owned(),
        })
    };
    let (api, body, extra) = request(link, transfer).ok_or_else(refused)?;
    let (status, wait, answer) = wetransfer_post(
        client, link, api, body, extra, headers, site_agent, jar, cancel,
    )
    .await?;
    match read_answer(status.as_u16(), &answer) {
        Answer::File(file) => Ok(file),
        Answer::Refused(r) => Err(Error::Refused(r)),
        // No access: whether the transfer is gone (deleted, expired) or wants the browser.
        Answer::NoAccess => {
            let (api, body, extra) = prepare_request(link, transfer).ok_or_else(refused)?;
            let (status, _, answer) = wetransfer_post(
                client, link, api, body, extra, headers, site_agent, jar, cancel,
            )
            .await?;
            Err(Error::Refused(read_prepared(status.as_u16(), &answer)))
        }
        Answer::Busy => Err(Error::Throttled(status, wait)),
        Answer::Other => Err(Error::Status(status)),
    }
}

/// One JSON request to WeTransfer's API at `api` (`wetransfer_file`): its status, the wait it
/// asked for and its answer.
#[allow(clippy::too_many_arguments)]
async fn wetransfer_post(
    client: &Client,
    link: &Url,
    api: Url,
    body: String,
    extra: sites::wetransfer::Headers,
    headers: &HeaderMap,
    site_agent: bool,
    jar: Option<&crate::cookies::CookieJar>,
    cancel: &CancellationToken,
) -> Result<(StatusCode, Option<Duration>, Vec<u8>), Error> {
    let mut with = scoped_headers(headers, link, &api);
    for name in [header::RANGE, header::IF_RANGE, header::CONTENT_LENGTH] {
        with.remove(name);
    }
    let body = Bytes::from(body);
    let mut req = build(client, api, Some(&body), &with, site_agent, jar)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .timeout(WETRANSFER_API_WAIT);
    for (name, value) in extra {
        if let Ok(value) = header_value(&value) {
            req = req.header(header::HeaderName::from_static(name), value);
        }
    }
    let resp = cancellable(cancel, async { Ok(req.send().await?) }).await?;
    let status = resp.status();
    let wait = retry_after(resp.headers());
    let answer = read_up_to(resp, API_INFO_MAX, cancel).await?;
    Ok((status, wait, answer))
}

/// The address of the file number `file` of a game's `page` on itch.io (#2730, `sites::itch`):
/// the page asked with the download's headers there, then what its Download button asks, with the
/// cookies the page set.
async fn itch_file(
    client: &Client,
    page: &Url,
    file: &str,
    headers: &HeaderMap,
    site_agent: bool,
    jar: Option<&crate::cookies::CookieJar>,
    cancel: &CancellationToken,
) -> Result<Url, Error> {
    let mut with = headers.clone();
    for name in [header::RANGE, header::IF_RANGE] {
        with.remove(name);
    }
    let answered = |resp: Response| match resp.status() {
        StatusCode::OK => Ok(resp),
        s if is_bot_check(s, resp.headers()) => Err(Error::BotCheck),
        s => Err(Error::Status(s)),
    };
    let ask = build(client, page.clone(), None, &with, site_agent, jar).timeout(SITE_API_WAIT);
    let resp = answered(cancellable(cancel, async { Ok(ask.send().await?) }).await?)?;
    let at = resp.url().clone();
    let mut with = scoped_headers(&with, page, &at);
    add_cookies(&mut with, &set_cookies(resp.headers()));
    let html = read_up_to(resp, PAGE_PEEK, cancel).await?;
    let (to, form) = sites::itch::request(&at, &String::from_utf8_lossy(&html), file)
        .ok_or(Error::GotWebPage)?;
    let ask = build(client, to, Some(&Bytes::from(form)), &with, site_agent, jar)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .timeout(SITE_API_WAIT);
    let resp = answered(cancellable(cancel, async { Ok(ask.send().await?) }).await?)?;
    let answer = read_up_to(resp, API_INFO_MAX, cancel).await?;
    sites::itch::read_answer(&answer).map_err(Error::Refused)
}

/// How long a site's own page or API may take to give a file's address (`itch_file`).
const SITE_API_WAIT: Duration = Duration::from_secs(30);

/// How long WeTransfer's API may take to give a file's address (`wetransfer_file`).
const WETRANSFER_API_WAIT: Duration = Duration::from_secs(30);

/// Most redirects in a row that pages make themselves (`get`).
const MAX_PAGE_REDIRECTS: usize = 5;
/// Most times a site's form is posted in one look (`get`, `PageSays::Form`): a site that answers
/// with the form again now and then (LuluStream's, about a post in three) gives the file within
/// a few; one that never takes it is a web page after these. The first goes at once, each one
/// after it once `form_repost_pause` has passed.
const MAX_FORM_POSTS: usize = 5;
/// The pause before a form's first repost, doubled before each one after it (0.5 s, 1 s, 2 s,
/// 4 s): someone in a browser clicks again after a moment, and all five posts sent within 2.6 s
/// were refused twice in a row where posts further apart may be taken (#1593).
const FORM_REPOST_PAUSE: Duration = Duration::from_millis(500);

/// How long to wait before posting a site's form when it was already posted `posts` times in
/// this look: nothing before the first post, then `FORM_REPOST_PAUSE` doubling.
fn form_repost_pause(posts: usize) -> Duration {
    match posts {
        0 => Duration::ZERO,
        n => FORM_REPOST_PAUSE * 2u32.pow((n - 1).min(10) as u32),
    }
}
/// How much of a web page is read to find its redirect.
const PAGE_PEEK: usize = 256 << 10;
/// The longest wait a page asks for before it leads on that is kept.
const PAGE_WAIT: Duration = Duration::from_secs(10);

/// The first `max` bytes of `resp`'s body (all of it when shorter).
async fn read_up_to(
    mut resp: Response,
    max: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while body.len() < max {
        let chunk = cancellable(cancel, async { Ok(resp.chunk().await?) }).await?;
        let Some(chunk) = chunk else { break };
        body.extend_from_slice(&chunk);
    }
    body.truncate(max);
    Ok(body)
}

/// The most of a web page [`page_links`] reads.
pub(crate) const PAGE_LINKS_MAX: usize = 8 << 20;
/// The most of a web page [`page_videos`] reads: what it declares is in its head, or near it.
const PAGE_VIDEOS_MAX: usize = 2 << 20;

/// The web page at `url`, asked as a download's look asks (`get`: the user's proxy and agent,
/// the redirects and waiting pages it follows), read up to `max` bytes, with the address it came
/// from. None for an answer that isn't a web page (its body isn't read).
pub(crate) async fn web_page(
    url: Url,
    headers: HeaderMap,
    opts: &Options,
    max: usize,
) -> Result<(Url, Option<String>), Error> {
    let cancel = CancellationToken::new();
    let client = asking_client(opts, &url)?;
    // A site rule's Cookie is its own address's: what the page's waiting pages set is kept apart.
    let jar = opts.rule_headers.is_some().then(Default::default);
    let (resp, _, _) = get(
        &client,
        url,
        headers,
        None,
        opts.site_agent(),
        false,
        jar.as_ref(),
        &cancel,
    )
    .await?;
    let at = resp.url().clone();
    if !is_web_page(resp.headers()) {
        return Ok((at, None));
    }
    let page = read_up_to(resp, max, &cancel).await?;
    Ok((at, Some(String::from_utf8_lossy(&page).into_owned())))
}

/// The links on the web page at `url`, for Link grabber (#705): an address given on its own
/// (pasted, copied, in a list) that is a page lists the page's links, as the browser's
/// "Download all links" does. Read as [`web_page`] reads it, up to `PAGE_LINKS_MAX`, and its
/// links found by [`html::links`] against the address the page came from, which comes back
/// too. An answer that isn't a web page has no links.
pub async fn page_links(
    url: Url,
    headers: HeaderMap,
    opts: &Options,
) -> Result<(Url, Vec<Url>), Error> {
    let (at, page) = web_page(url, headers, opts, PAGE_LINKS_MAX).await?;
    let links = page.map(|p| html::links(&p, &at)).unwrap_or_default();
    Ok((at, links))
}

/// The videos the web page at `url` declares its own (#1076: its JSON-LD, Open Graph and
/// Twitter card, [`html::declared_videos`]), read as [`web_page`] reads it, up to
/// `PAGE_VIDEOS_MAX`, against the address the page came from, which comes back too. An answer
/// that isn't a web page declares none.
pub async fn page_videos(
    url: Url,
    headers: HeaderMap,
    opts: &Options,
) -> Result<(Url, html::DeclaredVideos), Error> {
    let (at, page) = web_page(url, headers, opts, PAGE_VIDEOS_MAX).await?;
    let videos = page
        .map(|p| html::declared_videos(&p, &at))
        .unwrap_or_default();
    Ok((at, videos))
}

/// A new address for `old` (a link signed for one load of its page, a video's stream or a
/// file's) on the web page at `page`, read as [`web_page`] reads it, up to `PAGE_LINKS_MAX`:
/// `old` under a new key, else a link naming the same file (`sites::same_file_link_where`), the
/// first of them `accept` takes (the caller's check that it is the same video or file: a page
/// may list another one at the same place first). None when the answer isn't a web page, or has
/// no such link.
pub async fn fresh_link_on_page(
    page: Url,
    old: &Url,
    headers: HeaderMap,
    opts: &Options,
    accept: impl Fn(&Url) -> bool,
) -> Result<Option<Url>, Error> {
    let (at, text) = web_page(page, headers, opts, PAGE_LINKS_MAX).await?;
    Ok(text.and_then(|t| crate::sites::same_file_link_where(&t, &at, old, accept)))
}

/// Where a page leads on to and after how long, from its `Refresh` value or a meta refresh's
/// `content` (`5; url=next.html`, `0;URL='https://…'`, `3, https://…`), relative to `base`.
/// None unless it leads to another http(s) address: a page that only reloads itself is the
/// answer.
fn refresh_target(value: &str, base: &Url) -> Option<(Duration, Url)> {
    let (delay, rest) = value.split_once([';', ','])?;
    let delay = delay
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d >= 0.0)?;
    let rest = rest.trim();
    // `url=` is optional; the address may be quoted.
    let target = match rest.get(..3) {
        Some(u) if u.eq_ignore_ascii_case("url") && rest[3..].trim_start().starts_with('=') => {
            rest[3..].trim_start()[1..].trim()
        }
        _ => rest,
    };
    let target = target
        .strip_prefix(['"', '\''])
        .map_or(target, |t| t.trim_end_matches(['"', '\'']));
    // A meta tag's value is HTML: `&amp;` and the like.
    let target = html::decode(target);
    let next = base.join(target.trim()).ok()?;
    let mut same = next.clone();
    same.set_fragment(base.fragment());
    (matches!(next.scheme(), "http" | "https") && same != *base).then(|| {
        (
            Duration::from_secs_f64(delay.min(PAGE_WAIT.as_secs_f64())),
            next,
        )
    })
}

/// The redirect a page's `<meta http-equiv="refresh" content="…">` makes (`refresh_target`).
fn meta_refresh(page: &[u8], base: &Url) -> Option<(Duration, Url)> {
    let page = String::from_utf8_lossy(page);
    html::tags(&page, "meta").find_map(|(_, tag)| {
        html::attribute(tag, "http-equiv")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"))
            .then(|| html::attribute(tag, "content"))
            .flatten()
            .and_then(|c| refresh_target(&c, base))
    })
}

/// The `name=value` pairs a response's `Set-Cookie` headers set.
pub(crate) fn set_cookies(h: &HeaderMap) -> Vec<String> {
    h.get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .map(str::trim)
        .filter(|c| c.contains('='))
        .map(str::to_owned)
        .collect()
}

/// `cookies` added to the request's `Cookie` header, each replacing one of the same name.
pub(crate) fn add_cookies(headers: &mut HeaderMap, cookies: &[String]) {
    if cookies.is_empty() {
        return;
    }
    let name = |c: &str| c.split('=').next().unwrap_or_default().trim().to_owned();
    let new: HashSet<String> = cookies.iter().map(|c| name(c)).collect();
    let mut all: Vec<String> = header_str(headers, header::COOKIE)
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|c| !c.is_empty() && !new.contains(&name(c)))
        .map(str::to_owned)
        .collect();
    all.extend(cookies.iter().cloned());
    if let Ok(v) = header_value(&all.join("; ")) {
        headers.insert(header::COOKIE, v);
    }
}

/// The first request of a download, retried as a connection is (`retry_wait`) when it fails
/// in a way a later try may not: a server busy at the moment the download starts no longer
/// fails the whole download. With the answer (and the headers to go on with, `get`), how long its
/// last request waited for it: a waiting page's delay isn't the server's time to first byte.
#[allow(clippy::too_many_arguments)]
async fn first_get(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    opts: &Options,
    expects: bool,
    shared: &Shared,
    cancel: &CancellationToken,
    own: Option<&OwnName<'_>>,
) -> Result<((Response, HeaderMap), Duration), Error> {
    let server = crate::hosts::server_of(url);
    let ((resp, headers, took), _) = first_try(opts, shared, cancel, &server, || {
        get_or_as_own(client, url, headers, opts, expects, cancel, own)
    })
    .await?;
    // #1460: an answer no larger than a page where the browser's file is larger than any, told
    // here so the address the browser's download ended at is asked instead (#630).
    if let Some(sent) = answer_size(resp.status(), resp.headers(), resp.content_length()) {
        not_the_file(opts.expected_size, sent)?;
    }
    Ok(((resp, headers), took))
}

/// MDM's own name, ready for a server that closes the connection of whatever claims to be a
/// browser without any answer (#3470, Hetzner's speed test files): asked with once, when the
/// first request was cut off (`cut_off`) for the second time, since a network may lose one
/// connection by itself.
///
/// Or the way back (`given`), for a site remembered under that name: when it is refused (403) or
/// cut off, the site is forgotten and asked once more as the download was given.
struct OwnName<'a> {
    opts: Options,
    client: Client,
    /// The first request goes under the remembered own name; `opts` are the ones as given.
    given: bool,
    /// The download's event log; none for a look.
    shared: Option<&'a Shared>,
    cuts: AtomicU32,
    through: AtomicBool,
}

impl<'a> OwnName<'a> {
    /// None when `opts` speaks under MDM's own name already or under one the user chose
    /// (`own_agent`), and for a form, which isn't sent once more than it was. With `given`,
    /// `opts` speak under the remembered own name, and `given` are the download's own: the last
    /// try, so no other name follows it.
    fn new(
        opts: &Options,
        given: Option<&Options>,
        url: &Url,
        headers: &HeaderMap,
        as_get: &AsGet,
        seen: &Arc<crate::server::ServerSeen>,
        shared: Option<&'a Shared>,
    ) -> Result<Option<Self>, Error> {
        let to = match given {
            Some(given) => Options {
                own_agent: None,
                agent_fallback: None,
                ..given.clone()
            },
            None => match own_agent(opts, headers).filter(|_| opts.post.is_none()) {
                Some(own) => speaking_own(opts, own),
                None => return Ok(None),
            },
        };
        Ok(Some(OwnName {
            client: client(&to, url, as_get, seen)?,
            opts: to,
            given: given.is_some(),
            shared,
            cuts: AtomicU32::new(0),
            through: AtomicBool::new(false),
        }))
    }

    /// The options and client to go on with, when the server answered MDM's own name, or when
    /// the remembered one was given up.
    fn through(self) -> Option<(Options, Client)> {
        self.through
            .load(Ordering::Relaxed)
            .then_some((self.opts, self.client))
    }

    fn event(&self, said: String) {
        if let Some(shared) = self.shared {
            shared.event(said);
        }
    }
}

/// `get` at `url` as `opts` say, and once as `own` when that is cut off the second time. The
/// cut-off stays the error told when its own name fails too. From a remembered own name back to
/// the options as given (`OwnName::given`): at the first 403 or cut-off, and that answer stands;
/// the usual retries of a lost connection go on as given.
async fn get_or_as_own(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    opts: &Options,
    expects: bool,
    cancel: &CancellationToken,
    own: Option<&OwnName<'_>>,
) -> Result<(Response, HeaderMap, Duration), Error> {
    let ask = async |client: &Client, opts: &Options| {
        get(
            client,
            url.clone(),
            headers.clone(),
            opts.post.as_ref(),
            opts.site_agent(),
            expects,
            opts.cookie_jar.as_deref(),
            cancel,
        )
        .await
    };
    let (client, opts) = match own {
        Some(own) if own.given && own.through.load(Ordering::Relaxed) => (&own.client, &own.opts),
        _ => (client, opts),
    };
    let asked = ask(client, opts).await;
    let (Err(e), Some(own)) = (&asked, own) else {
        return asked;
    };
    let host = url.host_str().unwrap_or("?");
    if own.given {
        if !(cut_off(e) || agent_refused(e)) || own.through.load(Ordering::Relaxed) {
            return asked;
        }
        crate::agent::forget_own(url);
        // A form isn't sent once more than it was.
        if own.opts.post.is_some() {
            return asked;
        }
        own.through.store(true, Ordering::Relaxed);
        own.event(format!(
            "{host}, asked as Mister Download Manager: {e}; asking once more as {}",
            own.opts.user_agent
        ));
        return ask(&own.client, &own.opts).await;
    }
    if !cut_off(e) || own.cuts.fetch_add(1, Ordering::Relaxed) != 1 {
        return asked;
    }
    own.event(format!(
        "{host}: the connection closed twice without an answer; asking once as Mister Download \
         Manager itself ({})",
        own.opts.user_agent
    ));
    match ask(&own.client, &own.opts).await {
        Ok(answer) => {
            own.through.store(true, Ordering::Relaxed);
            crate::agent::remember_own(url);
            own.event(format!(
                "{host}: answered Mister Download Manager under its own name; downloading so \
                 (remembered for this session)"
            ));
            Ok(answer)
        }
        Err(other @ (Error::Cancelled | Error::Adapter(_))) => Err(other),
        Err(other) => {
            own.event(format!("{host}, asked as Mister Download Manager: {other}"));
            asked
        }
    }
}

/// The whole file's size an answer gives: a 200's length, a 206's total; None when it doesn't
/// say (a chunked answer, a 206 of unknown total).
fn answer_size(status: StatusCode, headers: &HeaderMap, len: Option<u64>) -> Option<u64> {
    match status {
        StatusCode::OK => len,
        StatusCode::PARTIAL_CONTENT => parse_content_range(headers).ok().and_then(|(.., t)| t),
        _ => None,
    }
}

fn not_the_file_message(size: &Option<u64>, sent: &u64) -> String {
    match size {
        Some(size) => format!(
            "the server sent only {} where the browser's file is {} (a link that works once, or only in the browser): hold the configured key while clicking the link to let the browser download it",
            disk::human(*sent),
            disk::human(*size)
        ),
        None => format!(
            "the server sent only {} instead of the file (a link that works once, or only in the browser): hold the configured key while clicking the link to let the browser download it",
            disk::human(*sent)
        ),
    }
}

/// `Error::NotTheFile` when the server's answer, `sent` bytes in all, is no larger than a web
/// page (`PAGE_PEEK`) where the browser's own download of the link announced a file of `size`
/// bytes, larger than any page (#1460, `Options::expected_size`): an error, a notice or an empty
/// answer in the file's place, which a type alone doesn't tell (JSON, plain text, none). Sizes
/// that differ less are left alone: a file the server changed, a browser's estimate.
fn not_the_file(size: Option<u64>, sent: u64) -> Result<(), Error> {
    match size {
        Some(size) if size > PAGE_PEEK as u64 && sent <= PAGE_PEEK as u64 => {
            Err(Error::NotTheFile {
                size: Some(size),
                sent,
            })
        }
        _ => Ok(()),
    }
}

/// Maximum size of a short plain-text refusal checked by [`not_short_text_for_binary`] (#3829).
const SHORT_REFUSAL_PEEK: usize = 4096;

/// Expected file-header magic bytes for formats with unambiguous binary signatures (#3829).
/// Excludes [`PAGE_LIKE_EXTENSIONS`] (`doc`, `dot`, `xls`, `ppt`, `pps`) and plain-text formats.
fn expected_magic(expected_type: Option<&str>, name: &str) -> Option<&'static [&'static [u8]]> {
    const PK: &[&[u8]] = &[b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"];
    const PDF: &[&[u8]] = &[b"%PDF-"];
    const RAR: &[&[u8]] = &[b"Rar!\x1a\x07"];
    const SEVEN_Z: &[&[u8]] = &[b"7z\xbc\xaf\x27\x1c"];
    const GZIP: &[&[u8]] = &[b"\x1f\x8b\x08"];
    const PNG: &[&[u8]] = &[b"\x89PNG\r\n\x1a\n"];
    const JPEG: &[&[u8]] = &[b"\xff\xd8\xff"];
    const GIF: &[&[u8]] = &[b"GIF87a", b"GIF89a"];
    const WIN_BIN: &[&[u8]] = &[b"MZ", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"];
    const TEXT_EXTENSIONS: &[&str] = &[
        "txt", "csv", "tsv", "json", "xml", "md", "log", "ini", "cfg", "yaml", "yml", "toml", "rtf",
    ];

    let expected = expected_type.map(str::trim).filter(|t| !t.is_empty());
    if expected.is_some_and(is_web_page_type)
        || extension_in(name, PAGE_LIKE_EXTENSIONS)
        || extension_in(name, TEXT_EXTENSIONS)
    {
        return None;
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if let Some(ext) = ext.as_deref() {
        let sigs = match ext {
            "zip" | "xlsx" | "xlsm" | "xlsb" | "docx" | "docm" | "dotx" | "pptx" | "ppsx"
            | "odt" | "ods" | "odp" | "epub" | "jar" | "apk" => Some(PK),
            "pdf" => Some(PDF),
            "rar" => Some(RAR),
            "7z" => Some(SEVEN_Z),
            "gz" | "tgz" => Some(GZIP),
            "png" => Some(PNG),
            "jpg" | "jpeg" => Some(JPEG),
            "gif" => Some(GIF),
            "exe" | "msi" | "dll" => Some(WIN_BIN),
            _ => None,
        };
        if sigs.is_some() {
            return sigs;
        }
    }
    // If the URL ended in `.html` after a redirect (e.g. `/error.html`), still honor a
    // non-page `expected_type` from the browser; only skip when no binary MIME was announced.
    let mime = expected?
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "application/zip"
        | "application/x-zip-compressed"
        | "application/epub+zip"
        | "application/java-archive"
        | "application/vnd.android.package-archive" => Some(PK),
        m if m.starts_with("application/vnd.openxmlformats-officedocument.")
            || m.starts_with("application/vnd.oasis.opendocument.") =>
        {
            Some(PK)
        }
        "application/pdf" => Some(PDF),
        "application/x-rar-compressed" | "application/x-rar" | "application/vnd.rar" => Some(RAR),
        "application/x-7z-compressed" => Some(SEVEN_Z),
        "application/gzip" | "application/x-gzip" => Some(GZIP),
        "image/png" => Some(PNG),
        "image/jpeg" => Some(JPEG),
        "image/gif" => Some(GIF),
        "application/x-msdownload"
        | "application/x-dosexec"
        | "application/vnd.microsoft.portable-executable" => Some(WIN_BIN),
        _ => None,
    }
}

fn is_svg_body(first: &[u8]) -> bool {
    let body = first.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(first);
    let start = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(body.len());
    let head = &body[start..];
    head.get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"<svg"))
        || head
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"<?xml"))
}

fn matches_expected_magic(first: &[u8], sigs: &[&[u8]]) -> bool {
    if sigs == [b"%PDF-" as &[u8]] {
        // PDF readers allow UTF-8 BOM or leading whitespace before `%PDF-` within first 1024 bytes.
        let window = &first[..first.len().min(1024)];
        return window.windows(5).any(|w| w == b"%PDF-");
    }
    if matches!(
        sigs,
        [b"\x89PNG\r\n\x1a\n"] | [b"\xff\xd8\xff"] | [b"GIF87a", b"GIF89a"]
    ) && is_svg_body(first)
    {
        return true;
    }
    sigs.iter().any(|sig| first.starts_with(sig))
}

/// Rejects a short (`<= 4 KiB`), uncompressed, valid UTF-8 text response when the expected format
/// has a known binary signature (`expected_magic`) and the body does not start with it (#3829).
async fn not_short_text_for_binary(
    body: Body,
    headers: &HeaderMap,
    known_size: Option<u64>,
    expected_type: Option<&str>,
    expected_size: Option<u64>,
    name: &str,
    cancel: &CancellationToken,
) -> Result<Body, Error> {
    if known_size.is_some_and(|n| n > SHORT_REFUSAL_PEEK as u64) {
        return Ok(body);
    }
    if !matches!(
        crate::coding::plan(headers, name),
        crate::coding::Plan::Plain
    ) {
        return Ok(body);
    }
    let Some(sigs) = expected_magic(expected_type, name) else {
        return Ok(body);
    };
    let (body, first) = peek(body, SHORT_REFUSAL_PEEK + 1, cancel).await?;
    if first.len() <= SHORT_REFUSAL_PEEK
        && !first.is_empty()
        && !matches_expected_magic(&first, sigs)
        && !first.contains(&0)
        && std::str::from_utf8(&first).is_ok()
    {
        return Err(Error::NotTheFile {
            size: expected_size.filter(|&n| n > first.len() as u64),
            sent: first.len() as u64,
        });
    }
    Ok(body)
}

/// [`not_the_file`] for an answer that doesn't say its size (chunked): its first bytes, up to
/// one more than a page has, are read (still first in the body returned); an answer that ends
/// before is no larger than a page. Nothing is read when the browser announced no larger file.
async fn not_short(
    body: Body,
    size: Option<u64>,
    cancel: &CancellationToken,
) -> Result<Body, Error> {
    if size.is_none_or(|n| n <= PAGE_PEEK as u64) {
        return Ok(body);
    }
    let (body, first) = peek(body, PAGE_PEEK + 1, cancel).await?;
    not_the_file(size, first.len() as u64)?;
    Ok(body)
}

/// What asking again says about an answer that ended without saying its length (#2222).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndSays {
    /// The file is as long as what arrived: it came whole.
    Whole,
    /// The file goes on past what arrived: cut short. Its size when the server said it.
    Short(Option<u64>),
    /// Nothing to go by: no size or range this time either, another version, no answer.
    Unknown,
}

/// How long the second look at a file whose end said nothing (#2222) may take: a server that
/// doesn't answer by then leaves it unchecked.
const END_CHECK_WAIT: Duration = Duration::from_secs(30);

/// The range a second look asks for after `got` bytes arrived without a length (#2222): from
/// the last byte that arrived, so that a whole file answers with that byte and its size, and a
/// longer one with the rest.
fn end_check_from(got: u64) -> u64 {
    got.saturating_sub(1)
}

/// The answer (`status`, `headers`) to a request for the bytes from [`end_check_from`] on, after
/// an answer whose headers were `first` ended at `got` bytes without saying its length (#2222):
/// its size (a 206's Content-Range, a 200's Content-Length) against what arrived. An answer for
/// another version (another ETag, Last-Modified or content coding) says nothing about this one.
/// A 200 is the whole file sent again, the range ignored: a file made as it is asked for (a zip
/// built on the fly, an export, a page) may come longer the second time, so a longer one counts
/// as this file only when both answers carry the same strong ETag or the same Last-Modified.
fn end_says(got: u64, first: &HeaderMap, status: StatusCode, headers: &HeaderMap) -> EndSays {
    let differs = |name: header::HeaderName| match (
        header_str(first, name.clone()),
        header_str(headers, name),
    ) {
        (Some(a), Some(b)) => a.trim() != b.trim(),
        _ => false,
    };
    if differs(header::ETAG)
        || differs(header::LAST_MODIFIED)
        || content_encoding(first) != content_encoding(headers)
    {
        return EndSays::Unknown;
    }
    let size = |total: u64| match total.cmp(&got) {
        std::cmp::Ordering::Equal => EndSays::Whole,
        std::cmp::Ordering::Greater => EndSays::Short(Some(total)),
        // Shorter than what arrived: not the file that came.
        std::cmp::Ordering::Less => EndSays::Unknown,
    };
    match status {
        StatusCode::PARTIAL_CONTENT => match parse_content_range(headers) {
            Ok((.., Some(total))) => size(total),
            // Its size unsaid, but bytes past the last one that arrived.
            Ok((start, end, None)) if start <= got && end >= got => EndSays::Short(None),
            _ => EndSays::Unknown,
        },
        StatusCode::OK => {
            let same_version = || {
                let strong = |h: &HeaderMap| {
                    header_str(h, header::ETAG)
                        .map(str::trim)
                        .filter(|e| !e.starts_with("W/"))
                        .map(str::to_owned)
                };
                let date = |h: &HeaderMap| {
                    header_str(h, header::LAST_MODIFIED).map(|d| d.trim().to_owned())
                };
                matches!((strong(first), strong(headers)), (Some(a), Some(b)) if a == b)
                    || matches!((date(first), date(headers)), (Some(a), Some(b)) if a == b)
            };
            match header_str(headers, header::CONTENT_LENGTH).and_then(|n| n.trim().parse().ok()) {
                Some(len) if len == got => EndSays::Whole,
                Some(len) if len > got && same_version() => EndSays::Short(Some(len)),
                _ => EndSays::Unknown,
            }
        }
        // Nothing from the last byte on: an empty file is whole; a longer one isn't this file.
        StatusCode::RANGE_NOT_SATISFIABLE if got == 0 => EndSays::Whole,
        _ => EndSays::Unknown,
    }
}

/// The server's answer to `asked`, `got` bytes in, ended without saying its length (#2222): with
/// a clean close (no length, no chunks) or its last chunk, which a cut connection, a proxy or the
/// server's own time limit sends as well as the file's real end. Asked once more for the bytes
/// from the last one that arrived (as connection 1 asked, through the browser-like connection
/// when it is the one that got through), its size says: Ok(true) when the file is whole,
/// `Error::ShortBody` when it goes on past what arrived, Ok(false) when nothing tells (said in
/// the download's log). A form's answer isn't asked again: a POST may do something each time.
#[allow(clippy::too_many_arguments)]
async fn check_end(
    got: u64,
    first: &HeaderMap,
    url: &Url,
    headers: &HeaderMap,
    post: Option<&Bytes>,
    client: &Client,
    browser: Option<&crate::browserlike::Browser>,
    opts: &Options,
    shared: &Shared,
    cancel: &CancellationToken,
) -> Result<bool, Error> {
    let says = if post.is_some() {
        EndSays::Unknown
    } else {
        let mut asked = headers.clone();
        asked.insert(header::RANGE, range_value_open(end_check_from(got)));
        let look = async {
            match browser {
                Some(b) => {
                    let (head, body, _) = b.get(url.clone(), asked, true, cancel).await?;
                    drop(body);
                    Ok((head.status, head.headers))
                }
                None => {
                    let req = build(
                        client,
                        url.clone(),
                        None,
                        &asked,
                        opts.site_agent(),
                        opts.cookie_jar.as_deref(),
                    );
                    // Its body isn't read: dropped, its connection closes.
                    let resp = req.send().await?;
                    Ok((resp.status(), resp.headers().clone()))
                }
            }
        };
        match cancellable(cancel, async {
            Ok(tokio::time::timeout(END_CHECK_WAIT, look).await)
        })
        .await?
        {
            Ok(Ok((status, h))) => end_says(got, first, status, &h),
            Ok(Err(Error::Cancelled)) => return Err(Error::Cancelled),
            Ok(Err(_)) | Err(_) => EndSays::Unknown,
        }
    };
    match says {
        EndSays::Whole => {
            shared.event(format!(
                "The server didn't say the file's size until asked again: {}, all of it arrived",
                disk::human(got)
            ));
            Ok(true)
        }
        EndSays::Short(total) => {
            shared.event(match total {
                Some(total) => format!(
                    "The server's answer ended at {} without saying its size, but the file is {}: it was cut short",
                    disk::human(got),
                    disk::human(total)
                ),
                None => format!(
                    "The server's answer ended at {} without saying its size, but the file goes on: it was cut short",
                    disk::human(got)
                ),
            });
            Err(Error::ShortBody)
        }
        EndSays::Unknown => {
            shared.event(format!(
                "The server never said the file's size, and asking again didn't tell: whether all of it arrived ({}) can't be checked",
                disk::human(got)
            ));
            Ok(false)
        }
    }
}

/// `attempt` retried as `first_get` does; with its result, how long the try that got it took.
/// `server`: where it asks (`hosts::server_of`), for a busy server's waits (`Busy`).
async fn first_try<T, F, Fut>(
    opts: &Options,
    shared: &Shared,
    cancel: &CancellationToken,
    server: &str,
    mut attempt: F,
) -> Result<(T, Duration), Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    let mut failures = 0;
    let mut silences = 0;
    let mut busy = Busy::default();
    let mut since = None;
    loop {
        let asked = std::time::Instant::now();
        match cancellable(cancel, attempt()).await {
            Ok(got) => return Ok((got, asked.elapsed())),
            // A server that stayed silent for the whole timeout, FIRST_SILENCES times: it fails
            // now, with why, rather than "Connecting..." for minutes (#2546, #2730).
            Err(e) if e.silent() && silences + 1 >= FIRST_SILENCES => return Err(e),
            Err(e @ Error::Throttled(_, after)) => {
                let Some(wait) = busy.next(opts, server, after) else {
                    return Err(e);
                };
                shared.event(busy_event(0, &e, &wait));
                shared.conn(0, |c| c.status = ConnStatus::Retrying(e.clone()));
                busy_wait(opts, cancel, server, wait).await?;
            }
            Err(e) if e.transient() && keep_trying(opts, failures + 1, &e, since) => {
                failures += 1;
                silences += u32::from(e.silent());
                since.get_or_insert_with(std::time::Instant::now);
                shared.event(format!("Connection 1: {e}; retrying"));
                shared.conn(0, |c| c.status = ConnStatus::Retrying(e.clone()));
                if let Some(delay) = retry_wait(opts, failures, &e) {
                    cancellable(cancel, async {
                        tokio::time::sleep(delay).await;
                        Ok(())
                    })
                    .await?;
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Run connections until the planner is complete. Respawns a connection when work is left
/// and none is running (e.g. the others retired). Opens more when the user raises the number of
/// connections while it runs (#2687); the extra ones close by themselves when it is lowered
/// (`Wanted::close`, in `worker`).
async fn supervise(ctx: Arc<Ctx>, first: Option<Body>) -> Result<(), Error> {
    let mut set = JoinSet::new();
    let probing = first.is_some();
    ctx.shared.with_planner(|p| p.set_stall_after(STALL_AFTER));
    if let Some(body) = first {
        // The probe's body is byte 0 onward: reserve that segment for connection 0 before any
        // other connection can split or take it.
        ctx.shared.with_planner(|p| p.assign(0, None));
        open_connection(&ctx, &mut set, 0, Some(body));
    }
    // No more connections than the host is known to allow.
    let host = ctx.target().url.host_str().unwrap_or("").to_owned();
    ctx.shared.wanted.start(ctx.opts.connections());
    let max = allowed(&ctx, &host, true);
    // A small file starts with fewer connections (one per INITIAL_PIECE): opened all at once
    // they would cut it into slivers and fetch some twice (benchmark 2026-10-30: 256 KiB took
    // 13-19 requests; IDM, which ramps up in waves, took 4). Later splits still go down to
    // `min_split` as connections free up.
    let size = ctx.shared.with_planner(|p| p.size());
    let by_size = u32::try_from(size.div_ceil(INITIAL_PIECE)).unwrap_or(u32::MAX);
    let max = max.min(by_size.max(1)).max(1);
    // A POST the server hasn't shown to take ranges: one connection, until a 206 says the
    // others may follow (a second POST may do the form's work twice). The browser-like
    // connection's (#668): while the first answer streams the whole file, a second connection
    // asks for a part of it, and the others follow its 206 (a site that refuses it leaves the
    // download on the first: `request`).
    // Its mirrors (#1693): compared with its own address before the other connections open, so
    // they can take their parts from them.
    if !ctx.opts.mirrors.is_empty() {
        vet_mirrors(&ctx).await;
    }
    let mut held = ctx.wait_for_ranges;
    let scouts = if probing && ctx.browser.is_some() {
        2
    } else {
        1
    };
    if !held {
        // Each connection's first request asks for its own share and no more (a resume on more
        // connections than it had shares what is left).
        ctx.shared.with_planner(|p| p.spread(max));
    }
    open_up_to(&ctx, &mut set, if held { scouts.min(max) } else { max }, 0);
    let mut last_err = None;
    loop {
        let joined = tokio::select! {
            joined = set.join_next() => match joined {
                Some(joined) => joined,
                None => break,
            },
            () = ctx.range_answered.notified(), if held => {
                held = false;
                // As many as wanted now (the number may have changed meanwhile).
                let max = allowed(&ctx, &host, false).min(by_size.max(1)).max(1);
                if ctx.browser.is_some() && ctx.shared.wanted.staying() < max as usize {
                    ctx.shared.event(format!(
                        "{host} takes ranges on the browser-like connection: {max} connections"
                    ));
                }
                open_up_to(&ctx, &mut set, max, 1);
                continue;
            }
            // The user changed the number while it runs (#2687): more open now; fewer close by
            // themselves. While the others wait for a range answer, they open with it; a server
            // that ignores ranges keeps its one connection.
            () = ctx.shared.wanted.changed() => {
                if !held
                    && ctx.ranges.load(Ordering::SeqCst) != RANGES_NO
                    && !ctx.shared.with_planner(|p| p.is_complete())
                {
                    let max = allowed(&ctx, &host, true);
                    let more = open_up_to(&ctx, &mut set, max, 1);
                    if more > 0 {
                        ctx.shared.event(format!(
                            "Connections: {more} more opened, {max} in all"
                        ));
                    }
                }
                continue;
            }
        };
        match joined.expect("worker panicked") {
            Err(e) if e.is_fatal() => {
                stop_connections(&ctx, &mut set).await;
                return Err(e);
            }
            // A connection only gives up with an error when no other one was working: the
            // others wait with nothing to take (`worker`), and would only repeat its tries.
            Err(e)
                if ctx
                    .shared
                    .with_planner(|p| p.active_workers() == 0 && !p.is_complete()) =>
            {
                stop_connections(&ctx, &mut set).await;
                return Err(e);
            }
            Err(e) => last_err = Some(e),
            Ok(()) => {}
        }
        let complete = ctx.shared.with_planner(|p| p.is_complete());
        // Every byte is in: the connections still asking (a retry under way, an answer late on
        // a busy machine) have nothing left to fetch. Stopped now, a late answer can't start
        // the download over (#136: a server without ranges sent the whole file twice).
        if complete {
            stop_connections(&ctx, &mut set).await;
            break;
        }
        if set.is_empty() {
            if let Some(e) = last_err.take() {
                return Err(e); // the last connection exhausted its retries
            }
            let id = ctx.shared.wanted.free_id(1);
            open_connection(&ctx, &mut set, id, None);
        }
    }
    mirror_summary(&ctx);
    Ok(())
}

/// The connections this download may have now: the number wanted (its options', or the one
/// set while it runs, #2687), no more than `host` is known to allow (`say`: said in the event
/// log).
fn allowed(ctx: &Ctx, host: &str, say: bool) -> u32 {
    let wanted = ctx
        .shared
        .wanted
        .get()
        .unwrap_or_else(|| ctx.opts.connections());
    let learned = ctx.opts.host_limits.as_ref().and_then(|h| h.cap(host));
    if let Some(cap) = learned.filter(|c| say && *c < wanted) {
        ctx.shared
            .event(format!("{host} allows {cap} connection(s) (learned)"));
    }
    learned.map_or(wanted, |c| c.min(wanted)).max(1)
}

/// Open connections, numbered from `from` on (the lowest free numbers), until `max` are open and
/// not closing. How many it opened.
fn open_up_to(
    ctx: &Arc<Ctx>,
    set: &mut JoinSet<Result<(), Error>>,
    max: u32,
    from: WorkerId,
) -> u32 {
    let mut opened = 0;
    while ctx.shared.wanted.staying() < max as usize {
        let id = ctx.shared.wanted.free_id(from);
        open_connection(ctx, set, id, None);
        opened += 1;
    }
    opened
}

/// Connection `id`'s task (`worker`), counted open until it ends (`Wanted`), however it ends.
fn open_connection(
    ctx: &Arc<Ctx>,
    set: &mut JoinSet<Result<(), Error>>,
    id: WorkerId,
    first: Option<Body>,
) {
    struct Ended(Arc<Shared>, WorkerId);
    impl Drop for Ended {
        fn drop(&mut self) {
            self.0.wanted.ended(self.1);
        }
    }
    ctx.shared.wanted.opened(id);
    let ended = Ended(ctx.shared.clone(), id);
    let ctx = ctx.clone();
    set.spawn(async move {
        let _ended = ended;
        worker(ctx, id, first).await
    });
}

/// Every byte is in: where they came from, in the event log (#1693). The own address's are the
/// rest (with what an earlier run had already).
fn mirror_summary(ctx: &Ctx) {
    let m = ctx.shared.mirrors.lock().unwrap();
    if m.is_empty() {
        return;
    }
    let from_mirrors: u64 = m.iter().map(|s| s.bytes).sum();
    let each: Vec<String> = m
        .iter()
        .map(|s| {
            format!(
                "mirror {} {}",
                crate::mirrors::place(&s.url),
                disk::human(s.bytes)
            )
        })
        .collect();
    drop(m);
    ctx.shared.event(format!(
        "Bytes by source: its own address {}, {}",
        disk::human(ctx.size.saturating_sub(from_mirrors)),
        each.join(", ")
    ));
}

/// Stop the connections still running, and wait until each has. They are told to stop, not
/// aborted: a connection aborted in a blocking read or write of the part file (the check of
/// its overlap, a write) leaves that call running, with the file open, after the download has
/// ended. A finished download then failed with "part file still in use", the rename's handle
/// still taken (#201: a connection taken over in its overlap check, on a busy machine), and a
/// stopped one went on writing after it had returned. Every wait of a connection ends on its
/// token, and a blocking call only takes as long as one read or write.
async fn stop_connections(ctx: &Ctx, set: &mut JoinSet<Result<(), Error>>) {
    ctx.cancel.cancel();
    while set.join_next().await.is_some() {}
    // None of them is connecting or receiving any more: a stopped download's list said
    // "Connecting..." on every connection that was asking when it stopped (#1577).
    for c in &mut ctx.shared.view.lock().unwrap().connections {
        c.finish();
    }
}

/// One connection: take an assignment, fetch it, repeat until there is nothing left to do.
async fn worker(ctx: Arc<Ctx>, id: WorkerId, mut first: Option<Body>) -> Result<(), Error> {
    let mut after = None;
    let mut failures = 0u32;
    let mut busy = Busy::default();
    // Bytes this connection had received at its last failure: progress since resets the budget.
    let mut at_last_failure = 0u64;
    let mut since = None;
    loop {
        if ctx.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        // Fewer connections wanted now (#2687): this one is over the number, between two pieces
        // of work (what it received is written): it closes, its part goes to the others.
        if ctx.shared.wanted.close(id) {
            ctx.shared.with_planner(|p| p.release(id));
            let wanted = ctx.shared.wanted.get().unwrap_or(1);
            ctx.shared.event(format!(
                "Connection {}: closed, {wanted} connection(s) wanted",
                id + 1
            ));
            ctx.shared.conn(id, |c| {
                c.status = ConnStatus::Closed { wanted };
                c.speed = 0;
            });
            return Ok(());
        }
        // Nothing worth splitting: a stalled connection's last piece (`receive` tells it to
        // reconnect), unless connections are quiet on purpose (`minds_slowness`).
        let stalls = minds_slowness(&ctx);
        let next = ctx.shared.with_planner(|p| {
            let a = p
                .assign(id, after.take())
                .or_else(|| stalls.then(|| p.take_stalled(id)).flatten());
            (a, p.is_complete())
        });
        let a = match next {
            (Some(a), _) => a,
            (None, true) => {
                ctx.shared.conn(id, ConnView::finish);
                return Ok(());
            }
            // Others are still at work: stay ready (no socket held) to take over from one that
            // stalls or fails, instead of leaving the end to it alone.
            (None, false) => {
                ctx.shared.conn(id, ConnView::finish);
                cancellable(&ctx.cancel, async {
                    tokio::time::sleep(IDLE_LOOK).await;
                    Ok(())
                })
                .await?;
                continue;
            }
        };
        // Its own address, or a mirror in use (#1693); the first answer is the own address's.
        let mut target = if first.is_some() {
            ctx.target()
        } else {
            ctx.target_for(id)
        };
        ctx.shared.conn(id, |c| {
            c.status = ConnStatus::Connecting;
            c.speed = 0;
            c.mirror = target.mirror;
        });

        // The server ignores ranges: only the probe's plain GET can bring data. While it
        // still streams it takes this segment over as it gets there; once it has stopped,
        // the download starts over on one connection.
        if first.is_none() && ctx.ranges.load(Ordering::SeqCst) == RANGES_NO {
            ctx.shared.with_planner(|p| p.release(id));
            return if ctx.shared.with_planner(|p| p.holds(0)) {
                ctx.shared.conn(id, ConnView::finish);
                Ok(())
            } else {
                Err(Error::NoRanges)
            };
        }
        let whole = first.is_some();
        // Re-fetch the last few bytes already on disk and compare them before going on.
        let overlap = if first.is_some() {
            0
        } else {
            a.written.min(ctx.opts.verify_overlap)
        };
        let result = match first.take() {
            Some(body) if a.from == 0 => {
                let to = request_end(&ctx, id, 0).unwrap_or(a.to);
                receive_all(&ctx, id, &mut target, Some(body), 0, to, 0, whole).await
            }
            Some(_) => Err(Error::BadRange(
                "probe segment no longer starts at 0".into(),
            )),
            None => {
                let to = request_end(&ctx, id, a.from).unwrap_or(a.to);
                receive_all(&ctx, id, &mut target, None, a.from, to, overlap, false).await
            }
        };
        let mirror = target.mirror;
        match result {
            Ok(Some(end)) => {
                failures = 0;
                busy.reset();
                if let Some(i) = mirror {
                    ctx.mirror_answered(i);
                }
                after = Some(end);
            }
            // A mirror's failure (#1693) is the mirror's: its part goes back to the others, and
            // this connection takes its next one from wherever it goes now.
            Err(e) if mirror.is_some() && crate::mirrors::mirror_fault(&e) => {
                ctx.shared.with_planner(|p| p.release(id));
                if !matches!(e, Error::SlowConnection) {
                    ctx.mirror_failed(mirror.unwrap_or(0), &e);
                }
            }
            Ok(None) => {
                // Preempted (another connection took the segment over): ask again.
                busy.reset();
                ctx.shared.with_planner(|p| p.release(id));
            }
            Err(Error::NoRanges) => {
                // The server ignores ranges: connection 0 (the probe) keeps the whole file if it
                // can, every other connection stops. If it can't have it all at once (it was
                // split), it still takes each segment over as it reaches it, while it streams.
                ctx.shared.with_planner(|p| p.release(id));
                return if ctx.shared.with_planner(|p| p.make_single(0) || p.holds(0)) {
                    ctx.shared.conn(id, ConnView::finish);
                    Ok(())
                } else {
                    Err(Error::NoRanges)
                };
            }
            Err(e) => {
                ctx.shared.with_planner(|p| p.release(id));
                if e.is_fatal() {
                    // What stopped the download shows on the connection that met it, not
                    // "Connecting..." (#1577).
                    if !matches!(e, Error::Cancelled) {
                        ctx.shared
                            .conn(id, |c| c.status = ConnStatus::Failed(e.clone()));
                    }
                    return Err(e);
                }
                // Shed: reconnect at once for the rest of the segment (not a failure).
                if matches!(e, Error::SlowConnection) {
                    ctx.shared.event(format!("Connection {}: {e}", id + 1));
                    continue;
                }
                let (working, receiving) = ctx
                    .shared
                    .with_planner(|p| (p.active_workers(), p.receiving_workers()));
                let others = working > 0;
                let server = crate::hosts::server_of(&target.url);
                // An extra connection refused while others work: the host's connection limit.
                // Once learned (twice seen), this connection retires instead of retrying — if the
                // others fill the cap. Below it the server most likely still counts a connection
                // of ours that just closed (a shed or a split reconnects at once): retry as usual
                // (benchmark 2026-10-29: retiring here left 50 MiB on one connection for 12 s).
                // An expired address's refusal says nothing about connections (#2730): below.
                let expired = e.link_dead() && sites::expiring(&target.url);
                if e.refused()
                    && !expired
                    && others
                    && let Some(limits) = &ctx.opts.host_limits
                {
                    let host = ctx.target().url.host_str().unwrap_or("").to_owned();
                    // Counted with our other downloads' connections to it (#2730): busy with
                    // theirs too, the server allows more than this download's, and a cap
                    // learned from this one's alone would hold later downloads below it.
                    let ours = (receiving as u32).max(crate::hosts::own_open(&server));
                    if let Some(cap) = limits.refused(&host, ours)
                        && working as u32 >= cap
                    {
                        ctx.shared.event(format!(
                            "Connection {}: {host} allows {cap} connection(s) (learned)",
                            id + 1
                        ));
                        ctx.shared
                            .conn(id, |c| c.status = ConnStatus::Retired { host, cap });
                        return Ok(());
                    }
                }
                // A dead or forbidden link is not retried. While other connections work it
                // means this extra one is refused (a per-client connection limit): retire it.
                if e.link_dead() {
                    // A redirected address that expired (signed CDN links): go where the
                    // original address leads now, if that is still this file.
                    if !matches!(e, Error::LinkExpired)
                        && ctx.refresh_target(target.generation).await
                    {
                        ctx.shared.conn(id, |c| c.status = ConnStatus::Connecting);
                        continue;
                    }
                    // A site's signed link (`sites::expiring`) is expired by its dead answer too,
                    // when no page is known to ask for a fresh one: a fresh address helps.
                    let e = match e {
                        Error::Status(_)
                            if ctx.origin.is_some() || sites::expiring(&target.url) =>
                        {
                            Error::LinkExpired
                        }
                        e => e,
                    };
                    ctx.shared
                        .conn(id, |c| c.status = ConnStatus::Failed(e.clone()));
                    return if others { Ok(()) } else { Err(e) };
                }
                let mut received = 0;
                ctx.shared.conn(id, |c| received = c.downloaded);
                // What was compared with a new address arrived too (`compare_kept`).
                received += ctx.compared.load(Ordering::Relaxed);
                if received > at_last_failure {
                    failures = 0;
                    busy.reset();
                    since = None;
                }
                at_last_failure = received;
                // A busy server (#2730): waited for while it may be busy with our own
                // connections, this download's or others'; its part went back to them above.
                if let Error::Throttled(_, wait_after) = e {
                    let Some(wait) = busy.next(&ctx.opts, &server, wait_after) else {
                        let others = ctx.shared.with_planner(|p| p.active_workers()) > 0;
                        ctx.shared
                            .conn(id, |c| c.status = ConnStatus::Failed(e.clone()));
                        return if others { Ok(()) } else { Err(e) };
                    };
                    ctx.shared.event(busy_event(id, &e, &wait));
                    ctx.shared
                        .conn(id, |c| c.status = ConnStatus::Retrying(e.clone()));
                    busy_wait(&ctx.opts, &ctx.cancel, &server, wait).await?;
                    continue;
                }
                failures += 1;
                since.get_or_insert_with(std::time::Instant::now);
                if !keep_trying(&ctx.opts, failures, &e, since) {
                    let others = ctx.shared.with_planner(|p| p.active_workers()) > 0;
                    ctx.shared
                        .conn(id, |c| c.status = ConnStatus::Failed(e.clone()));
                    return if others { Ok(()) } else { Err(e) };
                }
                ctx.shared
                    .event(format!("Connection {}: {e}; retrying", id + 1));
                ctx.shared
                    .conn(id, |c| c.status = ConnStatus::Retrying(e.clone()));
                if let Some(delay) = retry_wait(&ctx.opts, failures, &e) {
                    cancellable(&ctx.cancel, async {
                        tokio::time::sleep(delay).await;
                        Ok(())
                    })
                    .await?;
                }
            }
        }
    }
}

/// `Range: bytes=<from>-<from + len - 1>`.
fn range_value(from: u64, len: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("bytes={from}-{}", from + len - 1)).expect("ascii")
}

/// `Range: bytes=FROM-`: from `from` to the file's end, however long it is.
fn range_value_open(from: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("bytes={from}-")).expect("ascii")
}

/// Where connection `id`'s next request starting at `from` ends: its segment's end, or sooner
/// under `request_cap` (HTTP). None: the segment is no longer its own.
fn request_end(ctx: &Ctx, id: WorkerId, from: u64) -> Option<u64> {
    let end = from + ctx.shared.with_planner(|p| p.room(id, from))?;
    Some(match ctx.opts.cap().filter(|_| ctx.ftp.is_none()) {
        Some(cap) => end.min(from.saturating_add(cap)),
        None => end,
    })
}

/// Connection `id`'s part from `from`: `body` (the first answer) or a request for `[from, to)`;
/// then, under `request_cap`, one request after another on the same connection until its
/// segment is complete. As [`receive`]: the segment's end, or None when it was taken over.
#[allow(clippy::too_many_arguments)]
async fn receive_all(
    ctx: &Ctx,
    id: WorkerId,
    target: &mut Target,
    body: Option<Body>,
    from: u64,
    to: u64,
    overlap: u64,
    whole: bool,
) -> Result<Option<u64>, Error> {
    let (mut from, mut to, mut overlap, mut whole) = (from, to, overlap, whole);
    let mut body = body;
    loop {
        let b = match body.take() {
            Some(b) => b,
            None => {
                // Another connection may have dropped this mirror while we read the last piece
                // (#2532): switch to a live source before sending the segment's next request.
                if target.mirror.is_some_and(|i| !ctx.mirror_in_use(i)) {
                    *target = ctx.target_for(id);
                    ctx.shared.conn(id, |c| c.mirror = target.mirror);
                }
                // The bytes re-read to check the resume (`overlap`) count in the cap too.
                if let Some(cap) = ctx.opts.cap().filter(|c| overlap < *c && ctx.ftp.is_none()) {
                    to = to.min(from - overlap + cap);
                }
                request(ctx, target, from - overlap, to, Some(id)).await?
            }
        };
        // One of our connections to the server until its body ends: a busy server's refused
        // connections wait for it (#2730, `Busy`).
        let _ours = crate::hosts::OwnConnection::open(&crate::hosts::server_of(&target.url));
        match receive(ctx, id, b, from, to, overlap, whole).await? {
            Received::Complete(end) => return Ok(Some(end)),
            Received::Lost => return Ok(None),
            // The capped request came whole, its segment goes on: the next piece of it.
            Received::More(pos) => {
                let Some(end) = request_end(ctx, id, pos) else {
                    return Ok(None);
                };
                (from, to, overlap, whole) = (pos, end, 0, false);
            }
        }
    }
}

/// How one answer's body ended in [`receive`].
enum Received {
    /// The segment is complete, at this end.
    Complete(u64),
    /// Another connection took the segment over.
    Lost,
    /// All of a capped request (`request_cap`) came, up to here; the segment goes on.
    More(u64),
}

/// `GET` bytes `[from, to)`; checks the server returned exactly that range of the same file.
/// From a new address, nothing is taken before its copy is told for the download's file: by its
/// first answer, which costs nothing, else by comparing what is on disk with it.
async fn request(
    ctx: &Ctx,
    target: &Target,
    from: u64,
    to: u64,
    conn: Option<WorkerId>,
) -> Result<Body, Error> {
    if target.mirror.is_some() {
        let asked = std::time::Instant::now();
        let body = request_mirror(ctx, target, from, to).await?;
        ctx.answered_in(asked.elapsed());
        return Ok(body);
    }
    // Another connection may have found the address ended and gone on to the next one.
    let target = ctx.newest(target);
    if ctx.vouched(&target) {
        return Ok(request_part(ctx, &target, from, to, conn).await?.body);
    }
    if ctx.may_tell(&target) {
        let answer = request_part(ctx, &target, from, to, conn).await?;
        if ctx.tells_same(&answer) {
            ctx.vouch(&target, &answer.at, None);
            return Ok(answer.body);
        }
    }
    let target = compare_kept(ctx, target).await?;
    Ok(request_part(ctx, &target, from, to, conn).await?.body)
}

/// How many bytes one probe reads to find where the disk and the server stop agreeing
/// (`repair_disk`).
const REPAIR_PROBE: u64 = 4096;
/// How many rounds of comparing and cutting out bad ranges `repair_disk` makes before it
/// refuses a file that keeps differing at the places compared.
const REPAIR_ROUNDS: u32 = 8;

/// The bytes on disk (`segments`), as runs of adjacent ranges.
fn disk_runs(segments: &[crate::planner::SavedSegment]) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for s in segments.iter().filter(|s| s.cursor > s.start) {
        match runs.last_mut() {
            Some(last) if last.1 == s.start => last.1 = s.cursor,
            _ => runs.push((s.start, s.cursor)),
        }
    }
    runs
}

/// GET bytes `[from, to)` of the file (`size` bytes) to compare the disk with: a 206 for exactly
/// that range, of that file.
#[allow(clippy::too_many_arguments)]
async fn get_part(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    opts: &Options,
    from: u64,
    to: u64,
    size: u64,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Error> {
    let req = build(
        client,
        url.clone(),
        None,
        headers,
        opts.site_agent(),
        opts.cookie_jar.as_deref(),
    )
    .header(header::RANGE, format!("bytes={from}-{}", to - 1));
    let resp = cancellable(cancel, async { Ok(req.send().await?) }).await?;
    let head = Head::of(&resp);
    match head.status {
        StatusCode::PARTIAL_CONTENT => {}
        s if s == StatusCode::TOO_MANY_REQUESTS || s == StatusCode::SERVICE_UNAVAILABLE => {
            return Err(Error::Throttled(s, retry_after(&head.headers)));
        }
        s => return Err(Error::Status(s)),
    }
    let (start, end, total) = parse_content_range(&head.headers)?;
    if start != from || end + 1 != to || total != Some(size) {
        return Err(Error::BadRange(format!(
            "asked {from}-{}, got {start}-{end}",
            to - 1
        )));
    }
    let want = (to - from) as usize;
    let mut out = Vec::with_capacity(want);
    let mut body = Body::Http(resp);
    while out.len() < want {
        match cancellable(cancel, body.chunk()).await? {
            Some(chunk) => {
                let take = (want - out.len()).min(chunk.len());
                out.extend_from_slice(&chunk[..take]);
            }
            None => return Err(Error::ShortBody),
        }
    }
    Ok(out)
}

/// `len` bytes of `file` at `at`.
async fn disk_bytes(file: &File, at: u64, len: usize) -> Result<Vec<u8>, Error> {
    let file = file.try_clone()?;
    Ok(tokio::task::spawn_blocking(move || read_at(&file, at, len))
        .await
        .expect("reader panicked")?)
}

/// Compare `[from, from + len)` on disk with the server's copy: the first byte that differs and
/// one past the last (`[first, last)`), or None when they agree.
#[allow(clippy::too_many_arguments)]
async fn probe_disk(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    opts: &Options,
    file: &File,
    from: u64,
    len: u64,
    size: u64,
    cancel: &CancellationToken,
) -> Result<Option<(u64, u64)>, Error> {
    if len == 0 {
        return Ok(None);
    }
    let theirs = get_part(client, url, headers, opts, from, from + len, size, cancel).await?;
    let ours = disk_bytes(file, from, len as usize).await?;
    let Some(first) = (0..ours.len()).find(|&i| ours[i] != theirs[i]) else {
        return Ok(None);
    };
    let last = (first..ours.len())
        .rev()
        .find(|&i| ours[i] != theirs[i])
        .unwrap_or(first);
    Ok(Some((from + first as u64, from + last as u64 + 1)))
}

/// Where the bytes that differ from the server start, between `rs` (the run's start, good or not
/// probed) and `sf` (a byte known to differ): fetch again from here (`REPAIR_PROBE`-accurate).
#[allow(clippy::too_many_arguments)]
async fn bad_left(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    opts: &Options,
    file: &File,
    rs: u64,
    mut sf: u64,
    re: u64,
    size: u64,
    cancel: &CancellationToken,
) -> Result<u64, Error> {
    let mut step = REPAIR_PROBE;
    loop {
        if sf <= rs {
            return Ok(rs);
        }
        let len = (sf - rs).min(REPAIR_PROBE);
        let p = sf.saturating_sub(step).max(rs).min(sf - len).max(rs);
        match probe_disk(client, url, headers, opts, file, p, len, size, cancel).await? {
            Some((first, _)) => {
                sf = first;
                step = step.saturating_mul(2).min(re - rs);
            }
            None => {
                // `[p, p + len)` agrees: find the boundary between it and `sf`.
                let (mut lo, mut hi) = (p, sf);
                while hi - lo > REPAIR_PROBE {
                    let mid = lo + (hi - lo) / 2;
                    let len = (hi - mid).min(REPAIR_PROBE);
                    match probe_disk(client, url, headers, opts, file, mid, len, size, cancel)
                        .await?
                    {
                        Some(_) => hi = mid,
                        None => lo = mid,
                    }
                }
                return Ok(lo);
            }
        }
    }
}

/// One past the last byte that differs from the server, between `se` (one past a byte known to
/// differ) and `re` (the run's end): fetch again up to here (`REPAIR_PROBE`-accurate).
#[allow(clippy::too_many_arguments)]
async fn bad_right(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    opts: &Options,
    file: &File,
    mut se: u64,
    re: u64,
    size: u64,
    cancel: &CancellationToken,
) -> Result<u64, Error> {
    let mut step = REPAIR_PROBE;
    loop {
        if se >= re {
            return Ok(re);
        }
        let len = (re - se).min(REPAIR_PROBE);
        let target = se.saturating_add(step).min(re);
        let p = target.saturating_sub(len).max(se);
        match probe_disk(client, url, headers, opts, file, p, len, size, cancel).await? {
            Some((_, last)) => {
                se = last;
                step = step
                    .saturating_mul(2)
                    .min(re.saturating_sub(se).max(REPAIR_PROBE));
            }
            None => {
                // `[p, p + len)` agrees: find the end between `se` and `p`.
                let (mut lo, mut hi) = (se, p);
                while hi - lo > REPAIR_PROBE {
                    let mid = lo + (hi - lo) / 2;
                    let len = (hi - mid).min(REPAIR_PROBE);
                    match probe_disk(client, url, headers, opts, file, mid, len, size, cancel)
                        .await?
                    {
                        Some((_, last)) => lo = last.max(lo),
                        None => hi = mid,
                    }
                }
                return Ok(hi);
            }
        }
    }
}

/// Re-check the bytes on disk of an unfinished download (`saved`) against the copy at `url`,
/// and leave out of `saved.segments` the ranges where they differ: only those (and what was
/// never downloaded) are fetched again. For a server that gives nothing to tell the file by,
/// where `compare_kept` would stop the resume with "the file changed on the server" after a
/// server or proxy served a wrong part. A file that differs in more than a quarter of the
/// sampled places is refused as another file (`Error::FileChanged`). Returns the ranges found
/// different, in file order.
async fn repair_disk(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    opts: &Options,
    saved: &mut ResumeState,
    file: &File,
    cancel: &CancellationToken,
) -> Result<Vec<(u64, u64)>, Error> {
    let size = saved.size;
    let mut segments = saved.segments.clone();
    let mut bad_all: Vec<(u64, u64)> = Vec::new();
    let mut clean = false;
    for _ in 0..REPAIR_ROUNDS {
        let pieces = crate::kept::pieces(&segments, opts.cap());
        if pieces.is_empty() {
            clean = true;
            break;
        }
        let mut seeds: Vec<(u64, u64)> = Vec::new();
        let mut differing = 0usize;
        for &(from, to) in &pieces {
            let theirs = get_part(client, url, headers, opts, from, to, size, cancel).await?;
            let ours = disk_bytes(file, from, theirs.len()).await?;
            if ours == theirs {
                continue;
            }
            differing += 1;
            let first = (0..ours.len()).find(|&i| ours[i] != theirs[i]).unwrap();
            let last = (0..ours.len())
                .rev()
                .find(|&i| ours[i] != theirs[i])
                .unwrap();
            seeds.push((from + first as u64, from + last as u64 + 1));
        }
        // The bytes each connection checks before going on (the overlap check at a segment's
        // cursor): a mismatch there stops a resume too, and is a place to repair even when none
        // of the places above fell on the damaged bytes.
        for s in segments.iter().filter(|s| s.cursor > s.start) {
            let len = (s.cursor - s.start).min(REPAIR_PROBE);
            let from = s.cursor - len;
            if let Some((first, last)) =
                probe_disk(client, url, headers, opts, file, from, len, size, cancel).await?
            {
                seeds.push((first, last));
            }
        }
        if seeds.is_empty() {
            clean = true;
            break;
        }
        // One matching sample cannot prove a version with a shared prefix; refuse when more
        // than a quarter of the sampled places differ.
        if differing > 0 && differing * 4 > pieces.len() {
            return Err(Error::FileChanged);
        }
        let runs = disk_runs(&segments);
        let mut expanded: Vec<(u64, u64)> = Vec::new();
        for (sf, se) in crate::repair::merge_ranges(seeds) {
            if let Some(last) = expanded.last()
                && sf >= last.0
                && se <= last.1
            {
                continue;
            }
            let Some(&(rs, re)) = runs.iter().find(|&&(a, b)| a <= sf && sf < b) else {
                continue;
            };
            let left = bad_left(client, url, headers, opts, file, rs, sf, re, size, cancel).await?;
            let right = bad_right(client, url, headers, opts, file, se, re, size, cancel).await?;
            expanded.push((left.min(sf), right.max(se)));
        }
        let expanded = crate::repair::merge_ranges(expanded);
        let Some(next) = crate::repair::segments_repaired(size, &segments, &expanded) else {
            clean = true;
            break;
        };
        bad_all.extend(expanded);
        segments = next;
    }
    if !clean {
        return Err(Error::FileChanged);
    }
    saved.segments = segments;
    Ok(crate::repair::merge_ranges(bad_all))
}

/// Compare what is on disk with the copy at `target`, a new address whose server gives nothing
/// to tell it for the download's file by. The few bytes each part re-reads before it goes on
/// (`Options::verify_overlap`) tell another file, not another copy that differs here and there:
/// the parts of both then made one file.
///
/// What it catches: any difference in the bytes saved, up to `kept::WHOLE` of them; past that,
/// one that falls in the places compared (`kept::pieces`), so a file changed in a few bytes may
/// still pass. What isn't on disk yet can't be compared at all. Only a checksum tells for sure.
///
/// One request after another, on one connection: the others wait for its outcome, so a server
/// that limits connections has no more of them than it had. A failure is the connection's, tried
/// again as any; what was compared until then isn't asked again, and counts as progress
/// (`Ctx::compared`), so a line that cuts every answer short still gets there.
///
/// An address may end before the comparison does (a file host's link good for a while). The next
/// one goes on with it only when its answer carries the marks all the answers before carried: the
/// same copy. Else it begins again, for what was compared says nothing of another copy, and so at
/// most [`COMPARISONS`] times while nothing new gets on the disk; then the download stops, its
/// link expired.
///
/// The target compared: the download's newest, when another connection went on from `target`.
async fn compare_kept(ctx: &Ctx, target: Target) -> Result<Target, Error> {
    let mut comparing = ctx.comparing.lock().await;
    let target = ctx.newest(&target);
    if ctx.vouched(&target) {
        return Ok(target);
    }
    if ctx.cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let generation = target.generation;
    let before = comparing.take();
    if before
        .as_ref()
        .is_some_and(|c| c.generation == generation && c.differs)
    {
        *comparing = before;
        return Err(Error::FileChanged);
    }
    let mut c = match before {
        Some(c) if c.generation == generation && !c.left.is_empty() => c,
        before => {
            let saved = ctx.shared.with_planner(|p| p.save());
            let on_disk = saved.iter().map(|s| s.cursor - s.start).sum();
            match before.filter(|c| on_disk <= c.on_disk) {
                Some(c)
                    if !c.left.is_empty()
                        && c.marks
                            .as_ref()
                            .is_some_and(|m| *m != Validators::default()) =>
                {
                    c
                }
                c => begin_comparing(ctx, &target, &saved, on_disk, c.map_or(0, |c| c.begun)),
            }
        }
    };
    let mut at = target.url.clone();
    let result = loop {
        if c.begun > COMPARISONS && !c.left.is_empty() {
            break Err(Error::LinkExpired);
        }
        let Some((from, to)) = c.left.last().copied() else {
            break Ok(());
        };
        // Another address than the pieces before were compared with: the same copy?
        let same_as = c.marks.as_ref().filter(|_| c.generation != generation);
        match compare_piece(ctx, &target, from, to, same_as).await {
            // Told by the answer itself.
            Ok(Compared::Known(from_there)) => {
                at = from_there;
                c.marks = None;
                break Ok(());
            }
            Ok(Compared::Another) => {
                let saved = ctx.shared.with_planner(|p| p.save());
                c = begin_comparing(ctx, &target, &saved, c.on_disk, c.begun);
            }
            Ok(Compared::Same {
                upto,
                from_there,
                marks,
                ended,
            }) => {
                at = from_there;
                c.generation = generation;
                c.marks = Some(match c.marks.take() {
                    None => *marks,
                    Some(m) if m.same_copy(&marks) => m,
                    Some(_) => Validators::default(),
                });
                ctx.compared.fetch_add(upto - from, Ordering::Relaxed);
                c.left.pop();
                if upto < to {
                    c.left.push((upto, to));
                }
                if let Err(e) = ended {
                    break Err(e);
                }
            }
            Err(e) => {
                if matches!(e, Error::FileChanged) {
                    ctx.shared.event(format!(
                        "The copy at {} is another one: it differs from what is on disk",
                        target.url.host_str().unwrap_or("?")
                    ));
                    c.generation = generation;
                    c.differs = true;
                }
                break Err(e);
            }
        }
    };
    if result.is_ok() {
        ctx.vouch(&target, &at, c.marks.clone());
        // Nothing of this comparison stays but how many were begun: another copy met at this
        // address later (`other_server_copy`) is compared from the start.
        c.left.clear();
    }
    *comparing = Some(c);
    result.map(|()| target)
}

/// The comparison of what is `saved` with the copy at `target`, from the start, after `begun`
/// others with as much on the disk.
fn begin_comparing(
    ctx: &Ctx,
    target: &Target,
    saved: &[crate::planner::SavedSegment],
    on_disk: u64,
    begun: u32,
) -> Comparing {
    let host = target.url.host_str().unwrap_or("?");
    let mut left = crate::kept::pieces(saved, ctx.opts.cap());
    left.reverse();
    if begun == COMPARISONS && !left.is_empty() {
        ctx.shared.event(format!(
            "The addresses of {host} end before what is on disk was compared with their copy ({begun} tries): a fresh one is needed"
        ));
    } else if begun < COMPARISONS && !left.is_empty() {
        ctx.shared.event(format!(
            "Nothing {host} says tells whether its copy is this file: comparing {} of the {} on disk with it",
            disk::human(left.iter().map(|(from, to)| to - from).sum()),
            disk::human(on_disk),
        ));
    }
    Comparing {
        generation: target.generation,
        left,
        marks: None,
        on_disk,
        begun: begun.saturating_add(1),
        differs: false,
    }
}

/// What [`compare_piece`] found.
enum Compared {
    /// The answer, from this address, tells by itself that it is the download's file.
    Known(Url),
    /// The answer comes from another copy than the pieces compared before; none of it was read.
    Another,
    /// The bytes up to `upto` are those on disk; `ended`: why the answer stopped there, if that
    /// is before the piece's end.
    Same {
        upto: u64,
        from_there: Url,
        /// What the answer says its copy is.
        marks: Box<Validators>,
        ended: Result<(), Error>,
    },
}

/// One piece `[from, to)` of [`compare_kept`]: what arrives of it is compared, all of it or not.
/// `same_as`: the marks of the copy the pieces before were compared with, at another address.
async fn compare_piece(
    ctx: &Ctx,
    target: &Target,
    from: u64,
    to: u64,
    same_as: Option<&Validators>,
) -> Result<Compared, Error> {
    let mut answer = request_part(ctx, target, from, to, None).await?;
    if ctx.tells_same(&answer) {
        return Ok(Compared::Known(answer.at));
    }
    if same_as.is_some_and(|m| !m.same_copy(&answer.marks)) {
        return Ok(Compared::Another);
    }
    let _ours = crate::hosts::OwnConnection::open(&crate::hosts::server_of(&target.url));
    let want = (to - from) as usize;
    let mut theirs = Vec::with_capacity(want);
    let ended = loop {
        if theirs.len() >= want {
            theirs.truncate(want);
            break Ok(());
        }
        match cancellable(&ctx.cancel, answer.body.chunk()).await {
            Ok(Some(chunk)) => theirs.extend_from_slice(&chunk),
            Ok(None) => break Err(Error::ShortBody),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(e) => break Err(e),
        }
    };
    // The connection (an FTP session, its login) serves the next piece.
    if ended.is_ok() {
        tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(Error::Cancelled),
            () = answer.body.done(false) => {}
        }
    }
    let (file, got) = (ctx.file.clone(), theirs.len());
    let ours = tokio::task::spawn_blocking(move || read_at(&file, from, got))
        .await
        .expect("reader panicked")?;
    if ours != theirs {
        let off = ours
            .iter()
            .zip(&theirs)
            .position(|(a, b)| a != b)
            .unwrap_or(0) as u64;
        ctx.shared.diag.mismatch(
            "compare",
            from + off,
            from,
            to,
            serde_json::json!({"length": theirs.len()}),
        );
        return Err(Error::FileChanged);
    }
    // They came over the network like any: the speed limits count them.
    cancellable(&ctx.cancel, async {
        ctx.shared.limiter.acquire(got as u64).await;
        if let Some(g) = &ctx.opts.global {
            g.acquire(got as u64).await;
        }
        Ok(())
    })
    .await?;
    Ok(Compared::Same {
        upto: from + got as u64,
        from_there: answer.at,
        marks: Box::new(answer.marks),
        ended,
    })
}

/// An answer to one request of [`request`].
struct PartAnswer {
    body: Body,
    /// It carries the marks of the download's file (`Ctx::same_marks`).
    same: bool,
    /// Its copy's own marks.
    marks: Validators,
    /// Where it came from, after redirects.
    at: Url,
}

/// One request of [`request`]. FTP: `REST from` and `RETR`.
async fn request_part(
    ctx: &Ctx,
    target: &Target,
    from: u64,
    to: u64,
    conn: Option<WorkerId>,
) -> Result<PartAnswer, Error> {
    let asked = std::time::Instant::now();
    let asking = Asking::new(ctx, target);
    if let Some(site) = &ctx.ftp {
        return match cancellable(&ctx.cancel, site.open_at(from, Some(ctx.size))).await {
            Ok(t) => {
                if from > 0 {
                    ctx.learn_ranges(true);
                }
                ctx.answered_in(asked.elapsed());
                Ok(PartAnswer {
                    body: Body::Ftp(t),
                    same: false,
                    marks: Validators::default(),
                    at: target.url.clone(),
                })
            }
            // REST refused ("not implemented", "syntax error") where it wasn't known to work.
            Err(Error::FtpReply {
                code: 500 | 501 | 502 | 504,
                ..
            }) if from > 0 && ctx.ranges.load(Ordering::SeqCst) != RANGES_YES => {
                ctx.learn_ranges(false);
                Err(Error::NoRanges)
            }
            Err(e) => Err(e),
        };
    }
    let if_range = ctx
        .validators
        .lock()
        .unwrap()
        .if_range(target.url.host_str())
        .and_then(|v| header_value(v).ok());
    let range = format!("bytes={from}-{}", to - 1);
    let (head, body) = match &ctx.browser {
        // The browser-like connection's own (#668): its redirects followed as `get` does.
        Some(b) => {
            let mut headers = target.headers.clone();
            headers.insert(header::RANGE, HeaderValue::from_str(&range).expect("ascii"));
            if let Some(v) = &if_range {
                headers.insert(header::IF_RANGE, v.clone());
            }
            let (head, body, _) = b
                .get(target.url.clone(), headers, true, &ctx.cancel)
                .await?;
            (head, body)
        }
        None => {
            let mut req = build(
                &ctx.client,
                target.url.clone(),
                target.post.as_ref(),
                &target.headers,
                ctx.opts.site_agent(),
                ctx.opts.cookie_jar.as_deref(),
            )
            .header(header::RANGE, range);
            if let Some(v) = &if_range {
                req = req.header(header::IF_RANGE, v);
            }
            let resp = cancellable(&ctx.cancel, async { Ok(req.send().await?) }).await?;
            (Head::of(&resp), Body::Http(resp))
        }
    };
    let took = asked.elapsed();
    ctx.shared.diag.response(conn, from, to, &head);
    // A resumed download asks nothing before its connections: the first one's answer is the
    // first it gets (#954).
    if let Some(seen) = ctx.shared.seen.get() {
        seen.connection_answered(&head);
    }
    // #668: the browser-like connection got the file, but the first part asked of it is refused
    // (403, the bot check's among them, or 412) or comes whole (its Range ignored, below): the
    // download goes on with the connection it has, as a browser downloads, the others unopened.
    if ctx.browser.is_some()
        && ctx.ranges.load(Ordering::SeqCst) == RANGES_UNKNOWN
        && matches!(head.status.as_u16(), 403 | 412)
    {
        browser_ranges_refused(ctx, &head, &format!("refused ({})", head.status));
        return Err(Error::NoRanges);
    }
    if head.status.is_success() && !ctx.web_page_ok && is_web_page(&head.headers) {
        return Err(Error::GotWebPage);
    }
    // Another copy's whole answer, with a digest, where the download has none yet to compare it
    // with: another connection's validated part may teach it in a moment (#1577), and the answer
    // is then judged by it (`copy_by_digest`). Before the copies' bytes are compared
    // (`other_copy`), which would leave the download without the digest; that comparison is for
    // when none comes.
    if head.status == StatusCode::OK && unproven_copy(ctx, if_range.as_ref(), &head) {
        await_digest(ctx).await?;
    }
    // #2730, #3486: another copy of the file under validators of its own (a CDN's origins or
    // edge servers, each with its own date, and ETag if any): its bytes are compared with the
    // download's copy's before any of it is taken. The same, the ranges go on with both; else it
    // is another version, as before.
    match other_copy(ctx, target, &head) {
        Some(OtherCopy::Vet(theirs)) => {
            drop(body);
            return match vet_copy(ctx, target, &theirs).await? {
                true => Err(Error::RangesUnavailable),
                false => Err(Error::FileChanged),
            };
        }
        Some(OtherCopy::Unknown) => {
            drop(body);
            ctx.shared.event(format!(
                "{} sent a part of the file from a copy that can't be compared with the download's",
                target.url.host_str().unwrap_or("?")
            ));
            return Err(Error::FileChanged);
        }
        None => {}
    }
    let same = ctx.same_marks(&head);
    // Only a part known to be the file's teaches its digest: a new address's may be another
    // copy's, which would then pass for the file by it.
    let validated =
        if_range.is_some() && (same || ctx.vouched(target) || ctx.holds_from(&head.url));
    match head.status {
        // A part of another file: its whole file's digest isn't the download's (#1577).
        StatusCode::PARTIAL_CONTENT if !digest_agrees(ctx, validated, &head) => {
            return Err(Error::FileChanged);
        }
        StatusCode::PARTIAL_CONTENT => {}
        // The same file under another ETag (each CDN node has its own): go on with the date.
        StatusCode::OK if per_node_etag(ctx, target, if_range.as_ref(), &head) => {
            return Err(Error::RangesUnavailable);
        }
        // Another server's copy, after the address moved there (a file host's fresh link):
        // its own ETag and date, the same length. Its validators are taken, and the bytes on
        // disk compared with its copy before any of it is (`compare_kept`).
        StatusCode::OK if other_server_copy(ctx, &head) => {
            return Err(Error::RangesUnavailable);
        }
        // Another copy of the file behind the same address (a CDN whose nodes fetch it from
        // different origins, #1577): its own ETag and date, but the whole file's digest the
        // download has. The ranges go on without `If-Range`, each answer checked by its digest.
        StatusCode::OK if copy_by_digest(ctx, if_range.as_ref(), &head) => {
            return Err(Error::RangesUnavailable);
        }
        // A full body for a ranged request once ranges are known to work: If-Range failed (the
        // file changed), unless it is still the same file and this answer just lacks the range.
        StatusCode::OK if ctx.ranges.load(Ordering::SeqCst) == RANGES_YES => {
            if same_file(ctx, &head) {
                return Err(Error::RangesUnavailable);
            }
            // Not the file any more: the site's page where it was, whatever its type says
            // (#701), else another file.
            if ctx.never_page && !ctx.web_page_ok {
                not_a_page(body, &ctx.cancel).await?;
            }
            return Err(Error::FileChanged);
        }
        // A full body before any part came (the ranges not known yet) whose whole-file digest
        // isn't the download's: not a server without ranges but another version of the file
        // (#1646). Taken for one, the download went on with its first connection alone and
        // nothing said the file had changed. Without a digest on either side it can't be told
        // from a server that ignores ranges, and goes on as one below.
        StatusCode::OK if other_version(ctx, &head) => {
            return Err(Error::FileChanged);
        }
        StatusCode::OK if ctx.browser.is_some() => {
            browser_ranges_refused(ctx, &head, "answered with the whole file");
            return Err(Error::NoRanges);
        }
        StatusCode::OK => {
            // One edge ignored the range, but another may already be sending its part
            // (#4108). Drop the whole body and stop counting this request before waiting
            // for the others, so two whole answers never wait for each other.
            drop(body);
            drop(asking);
            let same = same_file(ctx, &head);
            if same && ctx.gave_a_part(target.generation).await {
                return Err(Error::RangesUnavailable);
            }
            // Pausing while another answer is pending says nothing about range support.
            if ctx.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if !ctx.learn_ranges(false) && ctx.ranges.load(Ordering::SeqCst) == RANGES_YES {
                // The part arrived just as the wait ended.
                return Err(if same {
                    Error::RangesUnavailable
                } else {
                    Error::FileChanged
                });
            }
            return Err(Error::NoRanges);
        }
        s if s == StatusCode::TOO_MANY_REQUESTS || s == StatusCode::SERVICE_UNAVAILABLE => {
            return Err(Error::Throttled(s, retry_after(&head.headers)));
        }
        s => return Err(Error::Status(s)),
    }
    let (start, _, total) = parse_content_range(&head.headers)?;
    if start != from || total.is_some_and(|t| t != ctx.size) {
        return Err(Error::BadRange(format!(
            "asked {from}-{}, got {start}..",
            to - 1
        )));
    }
    ctx.learn_ranges(true);
    ctx.range_answered.notify_one();
    ctx.answered
        .fetch_max(target.generation + 1, Ordering::SeqCst);
    // The answer's own time: a comparison before it (`compare_kept`) isn't the server's.
    ctx.answered_in(took);
    Ok(PartAnswer {
        body,
        same,
        marks: marks_of(&head),
        at: head.url,
    })
}

/// `GET` bytes `[from, to)` of a mirror (#1693, `Target::mirror`): only its part of the same file
/// is taken. What it answers never changes what the download knows of its own server (its
/// ranges, its validators, where it is).
async fn request_mirror(ctx: &Ctx, target: &Target, from: u64, to: u64) -> Result<Body, Error> {
    let req = build(
        &ctx.client,
        target.url.clone(),
        None,
        &target.headers,
        ctx.opts.site_agent(),
        ctx.opts.cookie_jar.as_deref(),
    )
    .header(header::RANGE, format!("bytes={from}-{}", to - 1));
    let resp = cancellable(&ctx.cancel, async { Ok(req.send().await?) }).await?;
    mirror_part(ctx, &Head::of(&resp), from)?;
    Ok(Body::Http(resp))
}

/// Whether a mirror's answer is the part of the download's file from `from`: a 206 starting
/// there, of a file of the download's size, not a web page, and carrying no whole-file digest
/// other than the download's.
fn mirror_part(ctx: &Ctx, head: &Head, from: u64) -> Result<(), Error> {
    match head.status {
        StatusCode::PARTIAL_CONTENT => {}
        s if s == StatusCode::TOO_MANY_REQUESTS || s == StatusCode::SERVICE_UNAVAILABLE => {
            return Err(Error::Throttled(s, retry_after(&head.headers)));
        }
        s if s.is_success() => return Err(Error::NoRanges),
        s => return Err(Error::Status(s)),
    }
    if !ctx.web_page_ok && is_web_page(&head.headers) {
        return Err(Error::GotWebPage);
    }
    let digests = digests_of(&head.headers);
    if ctx.validators.lock().unwrap().same_digest(&digests) == Some(false) {
        return Err(Error::FileChanged);
    }
    let (start, _, total) = parse_content_range(&head.headers)?;
    if total != Some(ctx.size) {
        return Err(Error::FileChanged);
    }
    if start != from {
        return Err(Error::BadRange(format!("asked {from}.., got {start}..")));
    }
    Ok(())
}

/// How long the mirrors' comparison (`vet_mirrors`) may hold the download's other connections.
const VET_WAIT: Duration = Duration::from_secs(20);

/// Compare the download's mirrors with its own address before any part comes from them (#1693):
/// the same `mirrors::sample_ranges` from each must be the very bytes its own address sends.
/// One that differs, takes no ranges or fails isn't used. A download that can't take parts from
/// elsewhere (FTP, a form's POST, the browser-like connection, a server without ranges) uses
/// none. Runs once, as its connections start.
async fn vet_mirrors(ctx: &Ctx) {
    use crate::mirrors::{MirrorProblem, MirrorState};
    let own = ctx.target();
    let slots = crate::mirrors::slots(&ctx.opts.mirrors, &own.url, &own.headers);
    if slots.is_empty() {
        return;
    }
    let n = slots.len();
    *ctx.shared.mirrors.lock().unwrap() = slots;
    let set = |i: usize, state: MirrorState| {
        if let Some(m) = ctx.shared.mirrors.lock().unwrap().get_mut(i) {
            m.state = state;
        }
    };
    if ctx.ftp.is_some()
        || ctx.browser.is_some()
        || own.post.is_some()
        || ctx.size == 0
        || ctx.ranges.load(Ordering::SeqCst) == RANGES_NO
    {
        (0..n).for_each(|i| set(i, MirrorState::Dropped(MirrorProblem::Unsupported)));
        ctx.shared.event(
            "This download can't take parts from other addresses (FTP, a form, the browser-like connection or a server without ranges): its mirrors aren't used",
        );
        return;
    }
    (0..n).for_each(|i| set(i, MirrorState::Checking));
    ctx.shared.event(format!(
        "Comparing {n} mirror(s) with the download's own address"
    ));
    // The own address, when it is a new one, is told for the download's file first: that may take
    // longer than the mirrors may (a failure is met again below, and by the connections).
    if !ctx.vouched(&own) {
        drop(request(ctx, &own, 0, 1, None).await);
    }
    let ranges = crate::mirrors::sample_ranges(ctx.size);
    let compared = tokio::time::timeout(VET_WAIT, async {
        let own_bytes = match sample(ctx, &own, &ranges).await {
            Ok(b) => b,
            Err(e) => {
                ctx.shared.event(format!(
                    "The download's own address didn't send its parts to compare ({e}): its mirrors aren't used"
                ));
                return false;
            }
        };
        let checks = (0..n).filter_map(|i| ctx.mirror_target(i)).map(|t| {
            let (own_bytes, ranges) = (&own_bytes, &ranges);
            async move {
                let same = sample(ctx, &t, ranges).await.map(|b| b == *own_bytes);
                (t.mirror.unwrap_or(0), t.url, same)
            }
        });
        for (i, url, same) in futures::future::join_all(checks).await {
            let host = crate::mirrors::place(&url);
            let state = match same {
                Ok(true) => {
                    ctx.shared.event(format!(
                        "Mirror {host}: the same file (its size and its bytes at {} places match); parts come from it too",
                        ranges.len()
                    ));
                    MirrorState::InUse
                }
                Ok(false) => {
                    ctx.shared
                        .event(format!("Mirror {host}: its bytes differ; not used"));
                    MirrorState::Dropped(MirrorProblem::NotTheFile)
                }
                Err(e) => {
                    ctx.shared.event(format!("Mirror {host}: {e}; not used"));
                    MirrorState::Dropped(
                        crate::mirrors::drops_at_once(&e).unwrap_or(MirrorProblem::Failed(e)),
                    )
                }
            };
            set(i, state);
        }
        true
    })
    .await;
    // Not compared in time, or not at all: no part comes from them.
    let gave_up = !matches!(compared, Ok(true));
    let mut m = ctx.shared.mirrors.lock().unwrap();
    for slot in m.iter_mut() {
        if gave_up && matches!(slot.state, MirrorState::Checking | MirrorState::Waiting) {
            slot.state = MirrorState::Dropped(MirrorProblem::Unsupported);
        }
    }
}

/// The bytes of `ranges` from `target`, one request each, in order.
async fn sample(ctx: &Ctx, target: &Target, ranges: &[(u64, u64)]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    for &(from, to) in ranges {
        let body = request(ctx, target, from, to, None).await?;
        out.extend_from_slice(&take_bytes(ctx, body, (to - from) as usize).await?);
    }
    Ok(out)
}

/// The first `want` bytes of `body`; an answer that ends sooner is short.
async fn take_bytes(ctx: &Ctx, mut body: Body, want: usize) -> Result<Vec<u8>, Error> {
    let mut got = Vec::with_capacity(want);
    while got.len() < want {
        match cancellable(&ctx.cancel, body.chunk()).await? {
            Some(chunk) => got.extend_from_slice(&chunk),
            None => break,
        }
    }
    if got.len() < want {
        return Err(Error::ShortBody);
    }
    got.truncate(want);
    Ok(got)
}

/// How many times [`fetch_copy`] asks for a part before it gives up landing on its copy: which
/// copy answers is the CDN's choice, connection by connection.
const COPY_TRIES: usize = 8;

/// What [`other_copy`] makes of an answer.
#[derive(Debug, PartialEq, Eq)]
enum OtherCopy {
    /// Another copy of the file under this validator of its own (its strong ETag, else its
    /// date): its bytes are compared with the download's copy's (`vet_copy`).
    Vet(String),
    /// A part from a copy that can't be told for the download's: it carries no validator to ask
    /// it by (none, or a weak ETag without a date) while the ranges go without `If-Range`.
    Unknown,
}

/// Whether an answer comes from another copy than the download's. #2730: gedown.360safe.com's
/// CDN keeps one copy of an upload on each of its origins, written a minute apart, sends no ETag,
/// and answers an `If-Range` by one copy's date from the other with the whole file. #3486, #3535:
/// a CDN whose edge servers each keep their own copy, each with an ETag and a date of its own (a
/// file server's ETag is often made of the file's date and size), does the same with ETags.
/// - Once ranges are known to work, the whole file (200) at its length from a copy the download
///   doesn't know (`Validators::knows_etag`, `knows_date`) is compared.
/// - Once ranges go without `If-Range` (`Validators::by_copies`), nothing vouches for a part
///   (206) but the copy it comes from: it is taken only under a known strong ETag or a known
///   date, whatever its host; any other is compared, or refused when it carries nothing to ask
///   it by (or no total length that is the file's).
///
/// None: not that, judged as before (an answer under the download's date with another ETag is
/// `per_node_etag`'s; a download with a digest has #1577's rules, and one without meets this only
/// after waiting for it, `await_digest`; an
/// ETag from another host is `other_server_copy`'s; the browser-like connection and a form's
/// POST are asked as they were).
fn other_copy(ctx: &Ctx, target: &Target, head: &Head) -> Option<OtherCopy> {
    if ctx.browser.is_some() || target.post.is_some() || target.mirror.is_some() {
        return None;
    }
    let host = target.url.host_str();
    let etag = header_str(&head.headers, header::ETAG)
        .map(str::trim)
        .filter(|e| crate::state::is_strong_etag(e));
    let date = header_str(&head.headers, header::LAST_MODIFIED)
        .map(str::trim)
        .filter(|d| httpdate::parse_http_date(d).is_ok());
    let v = ctx.validators.lock().unwrap();
    if v.by_digest || !v.digests.is_empty() {
        return None;
    }
    let known = etag.is_some_and(|e| v.knows_etag(e)) || date.is_some_and(|d| v.knows_date(d));
    let theirs = etag.or(date).map(str::to_owned);
    match head.status {
        // Asked with `If-Range`, a part is the server's to vouch for, as before.
        StatusCode::PARTIAL_CONTENT if !v.by_copies() || known => None,
        StatusCode::PARTIAL_CONTENT => {
            let whole =
                matches!(parse_content_range(&head.headers), Ok((.., Some(t))) if t == ctx.size);
            Some(match theirs.filter(|_| whole) {
                Some(t) => OtherCopy::Vet(t),
                None => OtherCopy::Unknown,
            })
        }
        StatusCode::OK => {
            // A weak ETag: the server says its copies' bytes may differ.
            if known
                || (header_str(&head.headers, header::ETAG).is_some() && etag.is_none())
                || v.etag
                    .as_ref()
                    .is_some_and(|_| v.etag_host.as_deref() != host)
                || v.own_validator(host).is_none()
                || ctx.ranges.load(Ordering::SeqCst) != RANGES_YES
                || head.len != Some(ctx.size)
            {
                return None;
            }
            theirs.map(OtherCopy::Vet)
        }
        _ => None,
    }
}

/// Whether a validator is an ETag (`"…"`), not a date.
fn is_etag(validator: &str) -> bool {
    validator.starts_with('"')
}

/// Whether the copy under `theirs` (an ETag or a date, `other_copy`) is the download's file
/// (#2730, #3486): the bytes at `mirrors::sample_ranges`' places, asked of each copy by
/// `If-Range` with its own validator (`fetch_copy`), are the same, as a mirror's are compared
/// with the download's address (#1693). Then its validator is kept (`Validators::same_etags`,
/// `same_dates`) and the ranges go on without `If-Range`, an answer from either copy taken.
/// False when they differ (another version of the file), or when a copy never answered for its
/// part (the download's own version is nowhere to be found any more: the file changed). One
/// comparison at a time: the connections that meet the same copy meanwhile take its outcome.
async fn vet_copy(ctx: &Ctx, target: &Target, theirs: &str) -> Result<bool, Error> {
    let _one = ctx.vetting.lock().await;
    let ours = {
        let v = ctx.validators.lock().unwrap();
        if if_known(&v, theirs) {
            return Ok(true);
        }
        match v.own_validator(target.url.host_str()) {
            Some(d) => d.to_owned(),
            None => return Ok(false),
        }
    };
    let host = target.url.host_str().unwrap_or("?").to_owned();
    let what = match is_etag(theirs) {
        true => format!("ETag {theirs}"),
        false => format!("dated {theirs}"),
    };
    let ranges = crate::mirrors::sample_ranges(ctx.size);
    for &(from, to) in &ranges {
        let (Some(a), Some(b)) = (
            fetch_copy(ctx, target, from, to, &ours).await?,
            fetch_copy(ctx, target, from, to, theirs).await?,
        ) else {
            ctx.shared.event(format!(
                "{host} serves another copy of the file ({what}), which couldn't be compared with the download's"
            ));
            return Ok(false);
        };
        if a != b {
            ctx.shared.event(format!(
                "{host} serves another copy of the file ({what}) whose bytes differ"
            ));
            return Ok(false);
        }
    }
    {
        let mut v = ctx.validators.lock().unwrap();
        match is_etag(theirs) {
            true => v.same_etags.push(theirs.to_owned()),
            false => v.same_dates.push(theirs.to_owned()),
        }
    }
    ctx.shared.event(format!(
        "{host} serves another copy of the file ({what}): the same bytes at {} places; going on with both",
        ranges.len()
    ));
    Ok(true)
}

/// Whether the copy under `validator` (an ETag or a date) is already known to the download.
fn if_known(v: &Validators, validator: &str) -> bool {
    match is_etag(validator) {
        true => v.knows_etag(validator),
        false => v.knows_date(validator),
    }
}

/// The bytes `[from, to)` of the copy under `validator` (#2730, #3486: its ETag or its date):
/// asked with `If-Range` and that validator, each time on a connection of its own
/// (`Connection: close`: the CDN may pick another copy for the next), up to [`COPY_TRIES`] times
/// while another copy answers (in full, dropped unread). None: that copy never answered.
async fn fetch_copy(
    ctx: &Ctx,
    target: &Target,
    from: u64,
    to: u64,
    validator: &str,
) -> Result<Option<Vec<u8>>, Error> {
    let Ok(if_range) = header_value(validator) else {
        return Ok(None);
    };
    for _ in 0..COPY_TRIES {
        let req = build(
            &ctx.client,
            target.url.clone(),
            None,
            &target.headers,
            ctx.opts.site_agent(),
            ctx.opts.cookie_jar.as_deref(),
        )
        .header(header::RANGE, format!("bytes={from}-{}", to - 1))
        .header(header::IF_RANGE, if_range.clone())
        .header(header::CONNECTION, "close");
        let resp = cancellable(&ctx.cancel, async { Ok(req.send().await?) }).await?;
        let head = Head::of(&resp);
        match head.status {
            StatusCode::PARTIAL_CONTENT => {}
            s if s.is_success() => continue,
            s if s == StatusCode::TOO_MANY_REQUESTS || s == StatusCode::SERVICE_UNAVAILABLE => {
                return Err(Error::Throttled(s, retry_after(&head.headers)));
            }
            s => return Err(Error::Status(s)),
        }
        let from_there = parse_content_range(&head.headers)?.0 == from;
        let theirs = match is_etag(validator) {
            true => header_str(&head.headers, header::ETAG).map(str::trim) == Some(validator),
            false => header_str(&head.headers, header::LAST_MODIFIED).is_some_and(|d| {
                Validators {
                    last_modified: Some(validator.to_owned()),
                    ..Validators::default()
                }
                .knows_date(d)
            }),
        };
        if !from_there || !theirs {
            continue;
        }
        return take_bytes(ctx, Body::Http(resp), (to - from) as usize)
            .await
            .map(Some);
    }
    Ok(None)
}

/// The site takes no ranges on the browser-like connection (#668, `request`): learned once, and
/// told why in the event log.
fn browser_ranges_refused(ctx: &Ctx, head: &Head, why: &str) {
    if ctx.learn_ranges(false) {
        ctx.shared.event(format!(
            "{}: a part of the file asked on the browser-like connection was {why}; going on with one connection",
            head.url.host_str().unwrap_or("?")
        ));
    }
}

/// A full answer that still describes the file being downloaded: the same length and, when the
/// download has validators, the same one it would send.
fn same_file(ctx: &Ctx, resp: &Head) -> bool {
    let host = resp.url.host_str();
    let v = ctx.validators.lock().unwrap();
    let h = &resp.headers;
    let theirs = match v.if_range(host) {
        None => return resp.len == Some(ctx.size),
        Some(ours) if Some(ours) == v.etag.as_deref() => header_str(h, header::ETAG),
        Some(_) => header_str(h, header::LAST_MODIFIED),
    };
    resp.len == Some(ctx.size) && theirs.is_some() && theirs == v.if_range(host)
}

/// A full answer to an ETag `If-Range` that still matches by length and Last-Modified: the
/// ETag differs per node (CDNs, mirrors), not the file. The ETag is dropped for the rest of the
/// download, so the next request validates with the date (and the overlap check). At a new
/// address, what is on disk is compared first: the date alone doesn't tell for two ETags.
fn per_node_etag(ctx: &Ctx, target: &Target, sent: Option<&HeaderValue>, resp: &Head) -> bool {
    let mut v = ctx.validators.lock().unwrap();
    // Sent with an ETag (dates never start with a quote) — possibly one another connection has
    // just dropped, so don't compare it with the current one.
    let sent_etag = sent.is_some_and(|s| s.as_bytes().starts_with(b"\""));
    // Another node's ETag differs from the one sent. The same ETag is that too only from a
    // server that advertised ranges: one that didn't, answering in full, has no ranges (#136),
    // and is told so at once rather than after a round of retries.
    let theirs = header_str(&resp.headers, header::ETAG);
    let other_node = ctx.advertised
        || (theirs.is_some() && theirs.map(str::as_bytes) != sent.map(HeaderValue::as_bytes));
    let same = sent_etag
        && other_node
        && resp.len == Some(ctx.size)
        && v.last_modified.is_some()
        && header_str(&resp.headers, header::LAST_MODIFIED) == v.last_modified.as_deref();
    if same {
        v.etag = None;
        v.etag_host = None;
        if !ctx.vouched(target) {
            ctx.vouched.lock().unwrap().doubtful = true;
        }
    }
    same
}

/// The validators and digests an answer carries.
fn marks_of(resp: &Head) -> Validators {
    Validators {
        digests: digests_of(&resp.headers),
        ..Validators::from_response(
            header_str(&resp.headers, header::ETAG),
            header_str(&resp.headers, header::LAST_MODIFIED),
            header_str(&resp.headers, header::DATE),
            resp.url.host_str(),
        )
    }
}

/// A full answer from a server other than the one the download's validators came from (its
/// address moved: Rapidgator's fresh link may be on another of its servers, whose copy of the
/// file has its own ETag and date), with the file's length and validators of its own: that
/// server's are taken for the rest of the download, so its ranges are asked with them, once what
/// is on disk was compared with its copy.
fn other_server_copy(ctx: &Ctx, resp: &Head) -> bool {
    let mut v = ctx.validators.lock().unwrap();
    let host = resp.url.host_str();
    let theirs = marks_of(resp);
    let same = is_other_server_copy(&v, &theirs, &resp.url, resp.len == Some(ctx.size));
    if same {
        ctx.shared.event(format!(
            "{} has its own copy of the file (same size): going on with its version",
            host.unwrap_or("?")
        ));
        // Its marks say nothing of the bytes on disk: those are compared first (`compare_kept`).
        let mut vouched = ctx.vouched.lock().unwrap();
        vouched.generation = 0;
        vouched.doubtful = true;
        *v = theirs;
    }
    same
}

/// The decision of `other_server_copy`: `theirs` (the answer's validators, from `at`) is another
/// server's copy of the file when the download's validators came from another host, the length
/// is the file's, the answer has an ETag of its own, and both hosts are one file host's own
/// (`sites::expiring` for the answer, `sites::same_party` between the two). Any other site's
/// same-length answer under other validators is a file that changed on the server.
fn is_other_server_copy(ours: &Validators, theirs: &Validators, at: &Url, same_len: bool) -> bool {
    let host = at.host_str();
    let Some(old) = ours.etag_host.as_deref().filter(|old| Some(*old) != host) else {
        return false;
    };
    let mut was = at.clone();
    let party =
        sites::expiring(at) && was.set_host(Some(old)).is_ok() && sites::same_party(&was, at);
    party && same_len && theirs.etag.is_some() && theirs != ours
}

/// A full answer to an `If-Range` the copy it came from didn't match (its own ETag or date)
/// that still carries the whole file's digest the download has, at the file's length: another
/// copy of the same file. From then on the download asks its ranges without `If-Range` and
/// takes only answers that carry that digest (`digest_agrees`): a part of another version
/// carries another digest, or none, and is never written.
fn copy_by_digest(ctx: &Ctx, sent: Option<&HeaderValue>, resp: &Head) -> bool {
    if !refused_if_range(ctx, sent, resp) {
        return false;
    }
    let mut v = ctx.validators.lock().unwrap();
    if v.same_digest(&digests_of(&resp.headers)) != Some(true) {
        return false;
    }
    if !v.by_digest {
        v.etag = None;
        v.etag_host = None;
        v.last_modified = None;
        v.by_digest = true;
        ctx.shared.event(format!(
            "{} serves another copy of the file (its own ETag and date, the same content digest): going on by the digest",
            resp.url.host_str().unwrap_or("?")
        ));
    }
    true
}

/// A full answer, at the file's length, to an `If-Range` whose validator it doesn't carry: the
/// copy it came from isn't the one the download started on (or the file changed). The same
/// validator back means the server ignored the range (no ranges, or an edge without them).
fn refused_if_range(ctx: &Ctx, sent: Option<&HeaderValue>, resp: &Head) -> bool {
    let Some(sent) = sent.and_then(|s| s.to_str().ok()) else {
        return false;
    };
    let h = &resp.headers;
    let theirs = match sent.starts_with('"') {
        true => header_str(h, header::ETAG),
        false => header_str(h, header::LAST_MODIFIED),
    };
    theirs != Some(sent) && resp.len == Some(ctx.size)
}

/// A full answer that carries a whole-file digest of the same kind as the download's with
/// another value: another version of the file, whatever the ranges turn out to be.
fn other_version(ctx: &Ctx, resp: &Head) -> bool {
    let v = ctx.validators.lock().unwrap();
    v.same_digest(&digests_of(&resp.headers)) == Some(false)
}

/// How long an answer from another copy waits for the download to learn its digest.
const DIGEST_WAIT: Duration = Duration::from_secs(10);

/// [`refused_if_range`] with a digest, where the download has none yet (it started before MDM
/// kept them, or on an answer without one): the same file or another can't be told yet.
fn unproven_copy(ctx: &Ctx, sent: Option<&HeaderValue>, resp: &Head) -> bool {
    let v = ctx.validators.lock().unwrap();
    v.digests.is_empty()
        && !v.by_digest
        && refused_if_range(ctx, sent, resp)
        && !digests_of(&resp.headers).is_empty()
}

/// Wait, at most [`DIGEST_WAIT`], for another connection's validated part to teach the
/// download its digest (`digest_agrees`); then the answer is judged by it (`copy_by_digest`),
/// and without one it is a changed file, as before.
async fn await_digest(ctx: &Ctx) -> Result<(), Error> {
    let learned = ctx.digest_learned.notified();
    tokio::pin!(learned);
    learned.as_mut().enable();
    if !ctx.validators.lock().unwrap().digests.is_empty() {
        return Ok(());
    }
    cancellable(&ctx.cancel, async {
        let _ = tokio::time::timeout(DIGEST_WAIT, learned).await;
        Ok(())
    })
    .await
}

/// Whether a part's answer may be this file's by its digest: one it carries must be the
/// download's; once copies are told apart only by it (`by_digest`), it must carry one. A
/// download without a digest yet (started before MDM kept them, or on a server that sent none)
/// learns it from a part the server validated (`validated`: it was asked with `If-Range`): that
/// part is the version on disk, so its digest is too.
fn digest_agrees(ctx: &Ctx, validated: bool, resp: &Head) -> bool {
    let mut v = ctx.validators.lock().unwrap();
    let theirs = digests_of(&resp.headers);
    match v.same_digest(&theirs) {
        Some(same) => same,
        None if v.by_digest => false,
        None => {
            if validated && v.digests.is_empty() && !theirs.is_empty() {
                v.digests = theirs;
                ctx.digest_learned.notify_waiters();
            }
            true
        }
    }
}

/// The whole file's digests an answer carries, the same whatever its range (`name=value`):
/// object stores' and their CDNs' CRC-64 (Alibaba Cloud OSS, Tencent COS), the SHA-256 model
/// hubs send for a stored file (`X-Linked-ETag`: Hugging Face's, ModelScope's), Google Cloud
/// Storage's hashes and RFC 9530's `Repr-Digest`. Not `Content-MD5` or `Digest`, which may
/// describe only the part sent.
pub(crate) fn digests_of(h: &HeaderMap) -> Vec<String> {
    let mut found = Vec::new();
    for name in ["x-oss-hash-crc64ecma", "x-cos-hash-crc64ecma"] {
        if let Some(v) = h.get(name).and_then(|v| v.to_str().ok()).map(str::trim)
            && !v.is_empty()
            && v.bytes().all(|b| b.is_ascii_digit())
        {
            found.push(format!("{name}={v}"));
        }
    }
    if let Some(v) = h
        .get("x-linked-etag")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().trim_matches('"').to_ascii_lowercase())
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        found.push(format!("x-linked-etag={v}"));
    }
    for name in ["x-goog-hash", "repr-digest"] {
        for v in h.get_all(name).iter().filter_map(|v| v.to_str().ok()) {
            for part in v.split(',') {
                if let Some((algo, value)) = part.trim().split_once('=') {
                    let algo = algo.trim().to_ascii_lowercase();
                    let value = value.trim().trim_matches(':');
                    if !algo.is_empty() && !value.is_empty() {
                        found.push(format!("{name}:{algo}={value}"));
                    }
                }
            }
        }
    }
    found
}

fn header_str(h: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// A site's bot check turning the request away: Cloudflare's, which marks it
/// (`cf-mitigated: challenge`, #376), or Akamai's, whose edge answers a connection it takes for a
/// program's with its own 403 page ("Access Denied", served by `AkamaiGHost`, #771), where a
/// browser gets the file. The site's own 403 behind Akamai comes from its servers, not the edge's
/// page, and stays a plain refusal.
pub fn is_bot_check(status: StatusCode, h: &HeaderMap) -> bool {
    status == StatusCode::FORBIDDEN
        && (h
            .get("cf-mitigated")
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"challenge"))
            || (header_str(h, header::SERVER)
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("AkamaiGHost"))
                && is_web_page(h)))
}

#[cfg(test)]
mod bot_check_tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, header::HeaderValue::from_static(v));
        }
        h
    }

    /// Cloudflare's challenge and Akamai's edge refusal (#771) are bot checks; a 403 from the site
    /// itself, or Akamai's edge sending something other than its page, is not.
    #[test]
    fn bot_checks_are_cloudflares_challenge_and_akamais_edge_page() {
        let forbidden = StatusCode::FORBIDDEN;
        assert!(is_bot_check(
            forbidden,
            &headers(&[("cf-mitigated", "challenge")])
        ));
        let akamai = headers(&[("server", "AkamaiGHost"), ("content-type", "text/html")]);
        assert!(is_bot_check(forbidden, &akamai));
        assert!(!is_bot_check(StatusCode::NOT_FOUND, &akamai));
        assert!(!is_bot_check(
            forbidden,
            &headers(&[
                ("server", "AkamaiGHost"),
                ("content-type", "application/pdf")
            ])
        ));
        assert!(!is_bot_check(
            forbidden,
            &headers(&[("server", "nginx"), ("content-type", "text/html")])
        ));
        assert!(!is_bot_check(forbidden, &HeaderMap::new()));
    }

    #[test]
    fn sec_fetch_site_classifies_origin_site_and_cross() {
        let target = Url::parse("https://video.cizgivedizi.net/abc").unwrap();
        let same_site = Url::parse("https://cizgivedizi.net/dizi/bluey").unwrap();
        let same_origin = Url::parse("https://video.cizgivedizi.net/player").unwrap();
        let cross_site = Url::parse("https://example.com/watch").unwrap();

        assert_eq!(sec_fetch_site(Some(&same_origin), &target), "same-origin");
        assert_eq!(sec_fetch_site(Some(&same_site), &target), "same-site");
        assert_eq!(sec_fetch_site(Some(&cross_site), &target), "cross-site");
        assert_eq!(sec_fetch_site(None, &target), "none");
    }

    #[test]
    fn with_media_sec_fetch_sets_browser_media_headers() {
        let target = Url::parse("https://video.cizgivedizi.net/abc").unwrap();
        let mut h = HeaderMap::new();
        h.insert(
            header::REFERER,
            HeaderValue::from_static("https://cizgivedizi.net/dizi/bluey"),
        );
        let out = with_media_sec_fetch(&h, None, &target);
        assert_eq!(out.get("sec-fetch-site").unwrap(), "same-site");
        assert_eq!(out.get("sec-fetch-mode").unwrap(), "no-cors");
        assert_eq!(out.get("sec-fetch-dest").unwrap(), "video");
    }
}

pub(crate) fn is_web_page(h: &HeaderMap) -> bool {
    h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_web_page_type)
}

/// Computes `Sec-Fetch-Site` (`same-origin`, `same-site`, `cross-site`, or `none`) by comparing
/// the `Referer` / page URL against `target`.
pub fn sec_fetch_site(origin: Option<&Url>, target: &Url) -> &'static str {
    let Some(from) = origin else {
        return "none";
    };
    let (Some(fh), Some(th)) = (from.host_str(), target.host_str()) else {
        return "cross-site";
    };
    let fh = fh.to_ascii_lowercase();
    let th = th.to_ascii_lowercase();
    if from.scheme() == target.scheme()
        && fh == th
        && from.port_or_known_default() == target.port_or_known_default()
    {
        return "same-origin";
    }
    if matches!(from.scheme(), "http" | "https")
        && from.scheme() == target.scheme()
        && registrable_domain(&fh) == registrable_domain(&th)
    {
        return "same-site";
    }
    "cross-site"
}

/// Best-effort registrable domain (`eTLD+1`): for `Sec-Fetch-Site` comparison, and the site a
/// video look-up remembers its User-Agent for (`mdm_tools::agents`).
pub fn registrable_domain(host: &str) -> &str {
    let host = host.trim_end_matches('.');
    let mut parts = host.rsplit('.');
    let Some(tld) = parts.next() else {
        return host;
    };
    let Some(sld) = parts.next() else {
        return host;
    };
    let two_part_tld =
        tld.len() == 2 && matches!(sld, "co" | "com" | "org" | "net" | "edu" | "gov" | "ac");
    let keep = if two_part_tld { 3 } else { 2 };
    let mut dots = 0;
    for (idx, b) in host.bytes().enumerate().rev() {
        if b == b'.' {
            dots += 1;
            if dots == keep {
                return &host[idx + 1..];
            }
        }
    }
    host
}

/// Clones `headers` and adds browser `Sec-Fetch-*` headers for a media/subresource request.
fn with_media_sec_fetch(headers: &HeaderMap, page: Option<&Url>, target: &Url) -> HeaderMap {
    let mut out = headers.clone();
    let referer = header_str(headers, header::REFERER).and_then(|r| Url::parse(r).ok());
    let site = sec_fetch_site(referer.as_ref().or(page), target);
    if !out.contains_key("sec-fetch-site") {
        out.insert(
            header::HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static(site),
        );
    }
    if !out.contains_key("sec-fetch-mode") {
        out.insert(
            header::HeaderName::from_static("sec-fetch-mode"),
            HeaderValue::from_static("no-cors"),
        );
    }
    if !out.contains_key("sec-fetch-dest") {
        out.insert(
            header::HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static("video"),
        );
    }
    out
}

fn is_web_page_type(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml")
}

/// The server names what it sends (`Content-Disposition`): its own file, page or not.
pub(crate) fn named(h: &HeaderMap) -> bool {
    h.contains_key(header::CONTENT_DISPOSITION)
}

/// Where a download is saved under a name of its own (the browser's, the user's), that name.
fn dest_name(dest: &Destination) -> Option<&str> {
    match dest {
        Destination::File(p) | Destination::Free(p) => p.file_name().and_then(|n| n.to_str()),
        Destination::Dir(_) => None,
    }
}

/// Types of file a web page never is, by extension: documents, archives, programs, disk images,
/// audio, video and pictures. A name without one of these (a page's `.php`, no extension at all)
/// says nothing.
const FILE_EXTENSIONS: &[&str] = &[
    "doc",
    "docx",
    "docm",
    "dot",
    "dotx",
    "xls",
    "xlsx",
    "xlsm",
    "xlsb",
    "ppt",
    "pptx",
    "pps",
    "ppsx",
    "odt",
    "ods",
    "odp",
    "rtf",
    "pdf",
    "epub",
    "mobi",
    "djvu",
    "zip",
    "rar",
    "7z",
    "gz",
    "tgz",
    "bz2",
    "xz",
    "zst",
    "tar",
    "cab",
    "arj",
    "lz",
    "lzh",
    "exe",
    "msi",
    "msix",
    "msixbundle",
    "appx",
    "apk",
    "deb",
    "rpm",
    "appimage",
    "dmg",
    "pkg",
    "jar",
    "iso",
    "img",
    "vhd",
    "vhdx",
    "mp3",
    "m4a",
    "aac",
    "flac",
    "wav",
    "wma",
    "ogg",
    "opus",
    "mp4",
    "m4v",
    "mkv",
    "avi",
    "mov",
    "wmv",
    "flv",
    "webm",
    "mpg",
    "mpeg",
    "jpg",
    "jpeg",
    "png",
    "gif",
    "bmp",
    "webp",
    "tif",
    "tiff",
    "psd",
    "torrent",
];

/// Of [`FILE_EXTENSIONS`], the ones programs also save web pages under (a report "exported to
/// Excel" is an HTML table named `.xls`; Word opens a page named `.doc`): their bytes may be a
/// page's and still be the file.
const PAGE_LIKE_EXTENSIONS: &[&str] = &["doc", "dot", "xls", "ppt", "pps"];

/// A web page's own names.
const PAGE_EXTENSIONS: &[&str] = &["htm", "html", "xhtml", "shtml"];

fn extension_in(name: &str, list: &[&str]) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| list.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// The download expects a kind of file a web page isn't (#533): the browser's own download had
/// another type (`expected_type`), or its name (`name`, else the address's) is a file's, or the
/// browser announced a size no waiting page has (`expected_size`, #701). A web page in its
/// place, without a name of the server's, is an error (`Error::GotWebPage`). A page the browser
/// saved as one (`text/html`), a `.html` link, or a server's own type for the file
/// (`application/octet-stream`) are downloads like any other.
fn expects_other_file(
    expected_type: Option<&str>,
    expected_size: Option<u64>,
    name: Option<&str>,
    url: &Url,
) -> bool {
    if let Some(t) = expected_type.map(str::trim).filter(|t| !t.is_empty()) {
        return !is_web_page_type(t);
    }
    let name = name.map_or_else(|| naming::file_name(None, url), str::to_owned);
    extension_in(&name, FILE_EXTENSIONS)
        || (expected_size.is_some_and(|n| n > PAGE_PEEK as u64)
            && !extension_in(&name, PAGE_EXTENSIONS))
}

/// Types the browser gives files whose bytes never start as a web page's (besides every
/// picture but SVG, audio and video, and the Office and OpenDocument formats, which are zips).
const FILE_TYPES: &[&str] = &[
    "application/zip",
    "application/x-zip-compressed",
    "application/x-rar-compressed",
    "application/x-rar",
    "application/vnd.rar",
    "application/x-7z-compressed",
    "application/gzip",
    "application/x-gzip",
    "application/x-tar",
    "application/x-bzip2",
    "application/x-xz",
    "application/zstd",
    "application/x-zstd",
    "application/pdf",
    "application/epub+zip",
    "application/x-msdownload",
    "application/x-msdos-program",
    "application/x-dosexec",
    "application/vnd.microsoft.portable-executable",
    "application/x-msi",
    "application/x-ms-installer",
    "application/vnd.android.package-archive",
    "application/x-iso9660-image",
    "application/x-cd-image",
    "application/x-apple-diskimage",
    "application/vnd.debian.binary-package",
    "application/x-debian-package",
    "application/x-rpm",
    "application/x-redhat-package-manager",
    "application/java-archive",
    "application/x-bittorrent",
];

/// Whether the download is a kind of file whose bytes never start as a web page's (#701): an
/// archive, a program, a disk image, a PDF, a picture, audio or video, by its name (`name`) or,
/// when that names no such kind, the browser's own type for it (`expected_type`). Its first
/// bytes reading as HTML are then the site's page in its place (a countdown, a captcha), whatever
/// type the server sent them as. Never a download the browser had as a page, nor the old Office
/// formats ([`PAGE_LIKE_EXTENSIONS`]).
fn never_a_page(expected_type: Option<&str>, name: &str) -> bool {
    let expected = expected_type.map(str::trim).filter(|t| !t.is_empty());
    if expected.is_some_and(is_web_page_type) {
        return false;
    }
    if extension_in(name, FILE_EXTENSIONS) {
        return !extension_in(name, PAGE_LIKE_EXTENSIONS);
    }
    !extension_in(name, PAGE_EXTENSIONS)
        && expected.is_some_and(|t| {
            let mime = t
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match mime.split_once('/') {
                Some(("image", sub)) => sub != "svg+xml",
                Some(("audio" | "video", _)) => true,
                _ => {
                    FILE_TYPES.contains(&mime.as_str())
                        || mime.starts_with("application/vnd.openxmlformats-officedocument.")
                        || mime.starts_with("application/vnd.oasis.opendocument.")
                }
            }
        })
}

/// How many first bytes [`not_a_page`] reads: enough for a page's blank lines before its tag.
const PAGE_SNIFF_BYTES: usize = 1024;

/// The body, its first bytes (up to `want`, fewer at its end) read already and still first.
async fn peek(
    mut body: Body,
    want: usize,
    cancel: &CancellationToken,
) -> Result<(Body, Bytes), Error> {
    let mut seen: Vec<u8> = Vec::new();
    while seen.len() < want {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            n = body.chunk() => n?,
        };
        match next {
            Some(c) => seen.extend_from_slice(&c),
            None => break,
        }
    }
    let seen = Bytes::from(seen);
    Ok((Body::Prefixed(Some(seen.clone()), Box::new(body)), seen))
}

/// `Error::GotWebPage` when the body's first bytes are a web page's (#701), else the body, those
/// bytes still first. For a file [`never_a_page`] says isn't one, from its start.
async fn not_a_page(body: Body, cancel: &CancellationToken) -> Result<Body, Error> {
    let (body, first) = peek(body, PAGE_SNIFF_BYTES, cancel).await?;
    if sniffs_as_html(&first) {
        return Err(Error::GotWebPage);
    }
    Ok(body)
}

/// Bytes that start as an HTML document (after a byte order mark and white space).
fn sniffs_as_html(body: &[u8]) -> bool {
    let body = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
    let start = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(body.len());
    let head: Vec<u8> = body[start..]
        .iter()
        .take(16)
        .map(u8::to_ascii_lowercase)
        .collect();
    [
        "<!doctype html",
        "<html",
        "<head",
        "<body",
        "<title",
        "<meta",
        "<script",
        "<!--",
    ]
    .iter()
    .any(|t| head.starts_with(t.as_bytes()))
}

/// Whether the download is itself a web page (it was served as one, or is named like one).
fn expects_web_page(dest: &Path, content_type: Option<&str>) -> bool {
    content_type.is_some_and(is_web_page_type)
        || dest
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| extension_in(n, PAGE_EXTENSIONS))
}

#[cfg(test)]
mod web_page_tests {
    use super::*;

    fn url(u: &str) -> Url {
        u.parse().unwrap()
    }

    /// #533, #701: what says a file is expected where a web page came.
    #[test]
    fn a_file_is_expected_by_type_name_or_announced_size() {
        let link = url("https://drop.example/dl/AbC123");
        // The browser's own type for it, whichever its name.
        assert!(expects_other_file(
            Some("application/zip"),
            None,
            None,
            &link
        ));
        assert!(!expects_other_file(
            Some("text/html; charset=utf-8"),
            Some(300 << 20),
            Some("KtK.zip"),
            &link
        ));
        // Its name (the browser's, else the address's).
        assert!(expects_other_file(None, None, Some("KtK.zip"), &link));
        assert!(expects_other_file(
            None,
            None,
            None,
            &url("https://host.example/cedbo/hwinfo_8.60.zip")
        ));
        assert!(!expects_other_file(None, None, None, &link));
        // A size the browser announced, larger than any waiting page; never for a page's name.
        assert!(expects_other_file(None, Some(320 << 20), None, &link));
        assert!(!expects_other_file(None, Some(40 << 10), None, &link));
        assert!(!expects_other_file(
            None,
            Some(320 << 20),
            Some("big.html"),
            &link
        ));
    }

    /// #701: the kinds of file whose bytes never start as a page's, by name, else by type.
    #[test]
    fn archives_programs_and_media_are_never_pages() {
        for name in [
            "KtK.zip",
            "a.RAR",
            "x.7z",
            "setup.exe",
            "disk.iso",
            "v.mp4",
            "b.pdf",
        ] {
            assert!(never_a_page(None, name), "{name}");
        }
        // Programs write pages as old Office files; a page is a page; a name saying nothing.
        for name in [
            "report.xls",
            "letter.doc",
            "deck.ppt",
            "page.html",
            "AbC123",
            "x.bin",
        ] {
            assert!(!never_a_page(None, name), "{name}");
        }
        // The browser's type when the name says nothing.
        for t in [
            "application/zip",
            "application/x-rar-compressed",
            "video/mp4",
            "image/png",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ] {
            assert!(never_a_page(Some(t), "AbC123"), "{t}");
        }
        for t in [
            "application/octet-stream",
            "image/svg+xml",
            "text/plain",
            "",
        ] {
            assert!(!never_a_page(Some(t), "AbC123"), "{t}");
        }
        // The browser had it as a page: a page it is.
        assert!(!never_a_page(Some("text/html"), "KtK.zip"));
        // An old Office name, even with a file's type, may hold a page.
        assert!(!never_a_page(
            Some("application/vnd.ms-excel"),
            "report.xls"
        ));
    }

    #[test]
    fn a_pages_first_bytes_are_told_from_a_files() {
        for page in [
            &b"<!DOCTYPE html><html>"[..],
            b"\r\n\r\n   <html lang=ru>",
            b"\xEF\xBB\xBF<!-- generated --><!doctype html>",
            b"<HEAD><meta charset=utf-8>",
            b"<script>location='x'</script>",
        ] {
            assert!(sniffs_as_html(page), "{page:?}");
        }
        for file in [
            &b"PK\x03\x04\x14\0"[..],
            b"Rar!\x1a\x07\x01\0",
            b"MZ\x90\0",
            b"%PDF-1.7",
            b"",
            b"   ",
            b"<?xml version=\"1.0\"?><svg",
        ] {
            assert!(!sniffs_as_html(file), "{file:?}");
        }
    }

    /// A body as a server's answer sends it, in `chunks`.
    fn answer(chunks: &[&'static [u8]]) -> Body {
        let stream = futures::stream::iter(
            chunks
                .iter()
                .map(|c| Ok::<_, std::io::Error>(Bytes::from_static(c)))
                .collect::<Vec<_>>(),
        );
        let resp = http::Response::new(reqwest::Body::wrap_stream(stream));
        Body::Http(Response::from(resp))
    }

    async fn all(mut body: Body) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(c) = body.chunk().await.unwrap() {
            out.extend_from_slice(&c);
        }
        out
    }

    /// A body whose first bytes are a page's is refused, even after blank lines in chunks of
    /// their own; a file's comes whole, its first bytes still first.
    #[tokio::test]
    async fn not_a_page_keeps_a_files_bytes() {
        let cancel = CancellationToken::new();
        let page = answer(&[
            b"\r\n",
            b"\r\n  ",
            b"<!doctype html><title>Wait 30 s</title>",
        ]);
        assert!(matches!(
            not_a_page(page, &cancel).await,
            Err(Error::GotWebPage)
        ));
        let mut file: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        file[..4].copy_from_slice(b"PK\x03\x04");
        let leaked: &'static [u8] = Box::leak(file.clone().into_boxed_slice());
        let body = answer(&[&leaked[..4], &leaked[4..700], &leaked[700..]]);
        let kept = not_a_page(body, &cancel).await.unwrap();
        assert_eq!(all(kept).await, file);
        // A file shorter than what is looked at.
        let short = not_a_page(answer(&[b"Rar!"]), &cancel).await.unwrap();
        assert_eq!(all(short).await, b"Rar!");
    }

    /// #1460: an answer no larger than a page where the browser's file is larger than any is
    /// not the file; sizes that differ less, or no size from the browser, are left alone.
    #[test]
    fn an_answer_far_smaller_than_the_browsers_file_is_not_it() {
        let page = PAGE_PEEK as u64;
        // The report's: 117.65 MB announced, 4.65 KB sent.
        let report = 123_365_000;
        assert!(matches!(
            not_the_file(Some(report), 4_762),
            Err(Error::NotTheFile {
                size: Some(123_365_000),
                sent: 4_762
            })
        ));
        assert!(not_the_file(Some(report), 0).is_err(), "an empty answer");
        assert!(not_the_file(Some(page + 1), page).is_err());
        // The file, a file a little different (changed, re-encoded), or a larger one.
        assert!(not_the_file(Some(report), report).is_ok());
        assert!(not_the_file(Some(report), report - (5 << 20)).is_ok());
        assert!(not_the_file(Some(page + 1), page + 1).is_ok());
        // A browser's file no larger than a page: a small file is a small file.
        assert!(not_the_file(Some(page), 10).is_ok());
        assert!(not_the_file(Some(40 << 10), 4_762).is_ok());
        // Nothing announced (a link added by hand, Link grabber).
        assert!(not_the_file(None, 0).is_ok());
    }

    /// #1460: the size an answer gives, by its status.
    #[test]
    fn an_answers_size_by_its_status() {
        let mut h = HeaderMap::new();
        assert_eq!(answer_size(StatusCode::OK, &h, Some(4_762)), Some(4_762));
        assert_eq!(answer_size(StatusCode::OK, &h, None), None);
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_static("bytes 0-1023/123365000"),
        );
        assert_eq!(
            answer_size(StatusCode::PARTIAL_CONTENT, &h, Some(1024)),
            Some(123_365_000)
        );
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_static("bytes 0-1023/*"),
        );
        assert_eq!(
            answer_size(StatusCode::PARTIAL_CONTENT, &h, Some(1024)),
            None
        );
        assert_eq!(answer_size(StatusCode::NO_CONTENT, &h, Some(0)), None);
    }

    /// #1460: a chunked answer that ends before a page's size, where the browser's file is
    /// larger, is refused; a longer one comes whole, its first bytes still first; nothing is read
    /// without a larger file announced.
    #[tokio::test]
    async fn a_chunked_answer_is_read_as_far_as_a_page() {
        let cancel = CancellationToken::new();
        let big = Some(123_365_000);
        let json: &'static [u8] = b"{\"zt\":0,\"info\":\"link expired\"}";
        assert!(matches!(
            not_short(answer(&[&json[..5], &json[5..]]), big, &cancel).await,
            Err(Error::NotTheFile { sent: 30, .. })
        ));
        assert!(matches!(
            not_short(answer(&[]), big, &cancel).await,
            Err(Error::NotTheFile { sent: 0, .. })
        ));
        let file: Vec<u8> = (0..(PAGE_PEEK as u32 + 5000))
            .map(|i| (i % 251) as u8)
            .collect();
        let leaked: &'static [u8] = Box::leak(file.clone().into_boxed_slice());
        let body = answer(&[&leaked[..100], &leaked[100..70_000], &leaked[70_000..]]);
        let kept = not_short(body, big, &cancel).await.unwrap();
        assert_eq!(all(kept).await, file);
        let small = not_short(answer(&[json]), Some(40 << 10), &cancel)
            .await
            .unwrap();
        assert_eq!(all(small).await, json);
        let none = not_short(answer(&[json]), None, &cancel).await.unwrap();
        assert_eq!(all(none).await, json);
    }
}

/// Stream a response into the file at `from`. `Some(end)` when the segment is complete,
/// `None` when the segment was taken over by another connection.
///
/// Every chunk is claimed from the planner as soon as it arrives (not when the buffer is
/// written), so a split can never fall inside data this connection has already received.
///
/// Writing runs beside receiving (`Writer`): while the disk takes one write, what arrives waits
/// in memory, up to the connection's share of the download's budget (`hold_budget`), and only
/// then does the connection stand still for the disk (#361, #782, #2449).
async fn receive(
    ctx: &Ctx,
    id: WorkerId,
    mut body: Body,
    from: u64,
    to: u64,
    mut verify: u64,
    whole: bool,
) -> Result<Received, Error> {
    ctx.shared.conn(id, |c| c.status = ConnStatus::Receiving);
    let mut out = Writer::new(ctx, id, from);
    let mut trace = ctx.shared.diag.begin(id);
    // The probe's body (`whole`) is read once its part file is ready, which a phone's shared
    // storage took 2 s for: what the server sent meanwhile came in a burst, and counted from
    // the first read it made one connection "able to do" five times the server's pace. Every
    // connection at that pace was then slow and reconnected every 2 s, giving up the one
    // connection a server allowed (#2547). Counted from the answer, as the bytes came.
    let mut pace = match ctx.probe_answered.filter(|_| whole) {
        Some(answered) => Pace::since(answered),
        None => Pace::new(),
    };
    let mut checked = std::time::Instant::now();
    let mut look_up = tokio::time::interval(LOOK_UP_EVERY);
    look_up.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let next = {
            // One read, kept while the connection looks up (an FTP read would restart its
            // timeout).
            let mut read = std::pin::pin!(body.chunk());
            loop {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => break None,
                    n = &mut read => break Some(n),
                    _ = look_up.tick() => {
                        // Nothing arrives: what it holds goes to the disk all the same (a
                        // takeover may have left its segment waiting for just these bytes) ...
                        if out.pending() > 0
                            && let Some(end) = out.step(&mut pace).await?
                        {
                            return Ok(Received::Complete(end));
                        }
                        // Over the number of connections wanted now (#2687): it stops here,
                        // once what it holds is written.
                        if ctx.shared.wanted.over(id) {
                            return Ok(match out.finish(&mut pace).await? {
                                Some(end) => Received::Complete(end),
                                None => Received::Lost,
                            });
                        }
                        // ... and silent while the others receive, it reconnects; not while the
                        // disk sets the pace, as for a slow one (`too_slow`).
                        if minds_slowness(ctx)
                            && !disk_sets_the_pace(ctx)
                            && ctx.shared.with_planner(|p| p.stalled(id))
                        {
                            return match out.finish(&mut pace).await? {
                                Some(end) => Ok(Received::Complete(end)),
                                None => Err(Error::SlowConnection),
                            };
                        }
                    }
                }
            }
        };
        let Some(next) = next else {
            // Paused or stopped: the connection closes now, whatever the disk still has to do
            // (#1328), and what arrived is kept (it is claimed, so it is ours to write).
            drop(body);
            out.finish(&mut pace).await?;
            return Err(Error::Cancelled);
        };
        // `complete`: the segment ended where this connection had written (a split shortened it).
        let (ended, err, complete) = match next {
            Ok(Some(mut chunk)) => {
                trace.feed(&chunk);
                // The response starts `verify` bytes before `from`: they must equal the disk.
                if verify > 0 {
                    let k = verify.min(chunk.len() as u64);
                    let (file, at) = (ctx.file.clone(), from - verify);
                    let disk = tokio::task::spawn_blocking(move || read_at(&file, at, k as usize))
                        .await
                        .expect("reader panicked")?;
                    if disk[..] != chunk[..k as usize] {
                        let off = disk[..k as usize]
                            .iter()
                            .zip(&chunk[..k as usize])
                            .position(|(a, b)| a != b)
                            .unwrap_or(0) as u64;
                        ctx.shared.diag.mismatch(
                            "overlap",
                            at + off,
                            from - verify,
                            to,
                            serde_json::json!({
                                "overlap": verify,
                                "k": k,
                                "segment_from": from,
                                "segment_to": to,
                                "cursor": out.next(),
                            }),
                        );
                        out.finish(&mut pace).await?;
                        return Err(Error::FileChanged);
                    }
                    verify -= k;
                    chunk = chunk.slice(k as usize..);
                    if chunk.is_empty() {
                        continue;
                    }
                }
                let want = chunk.len() as u64;
                // Pay first: the wait is when other connections may split this segment, and
                // the claim below then grants only what still belongs to it. Stop ends the
                // wait (under a low limit it is seconds long; Stop used to wait it out).
                let paid = async {
                    ctx.shared.limiter.acquire(want).await;
                    if let Some(g) = &ctx.opts.global {
                        g.acquire(want).await;
                    }
                };
                let stopped = tokio::select! {
                    _ = ctx.cancel.cancelled() => true,
                    _ = paid => false,
                };
                if stopped {
                    // Not claimed yet: this chunk isn't ours to keep; what is, is written, the
                    // connection closed first.
                    drop(body);
                    out.finish(&mut pace).await?;
                    return Err(Error::Cancelled);
                }
                let at = out.next();
                // An answer that runs to the end of the file (`whole`: the probe's plain GET),
                // while ranges aren't known to work: at its segment's end it takes over the
                // split-off segments nothing has arrived for yet, rather than dropping bytes it
                // is already receiving for a range request the server may ignore.
                let keep_reading = whole && ctx.ranges.load(Ordering::SeqCst) != RANGES_YES;
                let claimed = ctx.shared.with_planner(|p| {
                    let Claim::Granted(mut n) = p.claim(id, at, want) else {
                        return None;
                    };
                    while keep_reading && n < want && p.absorb_next(id) {
                        match p.claim(id, at + n, want - n) {
                            Claim::Granted(m) => n += m,
                            Claim::Lost => break,
                        }
                    }
                    // Ending exactly at the boundary: take the next segment over too.
                    let full =
                        p.room(id, at + n) == Some(0) && !(keep_reading && p.absorb_next(id));
                    Some((n, full))
                });
                // Claimed bytes can't be taken over, so a lost segment has nothing waiting for
                // the disk (a write still running is waited for all the same, #201).
                let refund = |n: u64| {
                    ctx.shared.limiter.refund(n);
                    if let Some(g) = &ctx.opts.global {
                        g.refund(n);
                    }
                };
                let Some((n, full)) = claimed else {
                    refund(want);
                    out.finish(&mut pace).await?;
                    return Ok(Received::Lost);
                };
                if n < want {
                    refund(want - n);
                }
                if pace.received == 0
                    && n > 0
                    && let Some(limits) = &ctx.opts.host_limits
                {
                    // This connection's first data: tell the host's learned cap how many are
                    // receiving now.
                    let now = ctx.shared.with_planner(|p| p.receiving_workers()) as u32;
                    limits.working(ctx.target().url.host_str().unwrap_or(""), now);
                }
                out.push(&chunk[..n as usize]);
                pace.received += n;
                ctx.shared.received.fetch_add(n, Ordering::Relaxed);
                if checked.elapsed() >= Duration::from_millis(500) {
                    checked = std::time::Instant::now();
                    ctx.shared.conn(id, |c| c.speed = pace.speed());
                    note_best(ctx, &pace);
                    if should_shed(ctx, id, &pace, out.next()) {
                        out.finish(&mut pace).await?;
                        return Err(Error::SlowConnection);
                    }
                    // Over the number of connections wanted now (#2687): what it received is
                    // written, the rest of its part goes to the others (`worker` closes it).
                    if ctx.shared.wanted.over(id) {
                        return Ok(match out.finish(&mut pace).await? {
                            Some(end) => Received::Complete(end),
                            None => Received::Lost,
                        });
                    }
                }
                if full {
                    (false, None, None)
                } else {
                    match out.step(&mut pace).await? {
                        Some(end) => (false, None, Some(end)),
                        None => continue,
                    }
                }
            }
            Err(e) => (true, Some(e), None),
            Ok(None) => (true, None, None),
        };
        let complete = match complete {
            Some(end) => Some(end),
            None => out.finish(&mut pace).await?,
        };
        match complete {
            Some(end) => {
                note_best(ctx, &pace);
                // A segment another connection shortened leaves an HTTP body far from its end
                // (dropped); an FTP session is kept either way.
                if err.is_none() && (out.pos >= to || matches!(body, Body::Ftp(_))) {
                    // Not past a stop (`stop_connections` waits for this connection).
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => {}
                        () = body.done(ended) => {}
                    }
                }
                return Ok(Received::Complete(end));
            }
            // A capped request (`request_cap`) answered in full: the next one goes on.
            None if ended && err.is_none() && out.pos >= to && ctx.opts.cap().is_some() => {
                return Ok(Received::More(out.pos));
            }
            None if ended => return Err(err.unwrap_or(Error::ShortBody)),
            None => {}
        }
    }
}

/// A connection's received bytes on their way to the disk (`receive`): written and committed
/// up to `pos`, then the write the disk is taking now (one at a time, in order), then the
/// batches waiting in memory (`queue`), then `buf`, the batch still filling. Every byte claimed
/// and not yet written counts in `Shared::held`.
///
/// Every batch is a buffer of `BATCH` capacity that is filled, never grown, and handed to the
/// disk as it is: the memory the connection holds is its batches, counted by capacity
/// (`in_memory`), and `hold_cap` bounds that. It counted the bytes once, not the memory: a
/// batch grew past `BATCH` when a chunk overran it (Vec doubling), and a write joined its
/// batches into one buffer grown in steps up to `WRITE_MAX`, copying them; 0.5.2 kept one
/// buffer per connection, grown by doubling up to its share of the cap. A 4 GB download from a
/// fast server committed 967 MB in 0.5.2's window, 575 MB before this, 523 MB after (235 MB of
/// it the window's own); `tests/memory.rs` counts every allocation.
struct Writer<'a> {
    ctx: &'a Ctx,
    id: WorkerId,
    pos: u64,
    writing: Option<Writing>,
    queue: std::collections::VecDeque<Vec<u8>>,
    queued: u64,
    /// The batch filling: no buffer (capacity 0) until bytes come.
    buf: Vec<u8>,
    /// Written batches, emptied, for the next ones (at most `SPARE_MAX`).
    spare: Vec<Vec<u8>>,
    /// When `buf` was last closed: received bytes go to the disk at least `FLUSH_EVERY`.
    closed_at: std::time::Instant,
    /// The time the machine's own disk took for the writes waited for since this was last
    /// taken (`on_real_disk`): not the disk model's.
    real_disk: Duration,
}

/// The write the disk is taking (`Writer::send`): its task, which hands the batches back once
/// written, and how many bytes and batches it carries.
struct Writing {
    /// The written batches, and how long the machine's own disk took for them under the disk
    /// model (`on_real_disk`; zero without it).
    task: tokio::task::JoinHandle<(io::Result<Vec<Vec<u8>>>, Duration)>,
    bytes: u64,
    batches: usize,
}

impl<'a> Writer<'a> {
    fn new(ctx: &'a Ctx, id: WorkerId, from: u64) -> Self {
        Writer {
            ctx,
            id,
            pos: from,
            writing: None,
            queue: Default::default(),
            queued: 0,
            buf: Vec::new(),
            spare: Vec::new(),
            closed_at: std::time::Instant::now(),
            real_disk: Duration::ZERO,
        }
    }

    /// Bytes claimed and not written yet.
    fn pending(&self) -> u64 {
        self.writing.as_ref().map_or(0, |w| w.bytes) + self.queued + self.buf.len() as u64
    }

    /// The memory the bytes not written yet take: their batches' capacity.
    fn in_memory(&self) -> u64 {
        in_memory(
            self.writing.as_ref().map_or(0, |w| w.batches),
            self.queue.len(),
            self.buf.capacity(),
        )
    }

    /// The next byte to claim.
    fn next(&self) -> u64 {
        self.pos + self.pending()
    }

    /// `data` into batches: `buf` filled up to `BATCH` (a spare one, or a new one), then closed.
    fn push(&mut self, mut data: &[u8]) {
        self.ctx
            .shared
            .held
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        while !data.is_empty() {
            if self.buf.capacity() == 0 {
                self.buf = self
                    .spare
                    .pop()
                    .unwrap_or_else(|| Vec::with_capacity(BATCH));
            }
            let n = (BATCH - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() == BATCH {
                self.close();
            }
        }
    }

    /// After a chunk: once `buf` is a batch (`push` closes it) or `FLUSH_EVERY` old it goes to
    /// the disk, or waits in memory while the disk still takes an earlier write. Past `hold_cap`
    /// in memory, the connection waits for the disk. `Some(end)`: the segment is complete.
    async fn step(&mut self, pace: &mut Pace) -> Result<Option<u64>, Error> {
        if self.writing.as_ref().is_some_and(|w| w.task.is_finished())
            && let Some(end) = self.wait().await?
        {
            return Ok(Some(end));
        }
        if self.closed_at.elapsed() >= FLUSH_EVERY {
            self.close();
        }
        if self.writing.is_some() && self.in_memory() >= hold_cap(self.ctx) {
            let began = std::time::Instant::now();
            self.real_disk = Duration::ZERO;
            self.on_disk(true);
            let done = self.wait().await;
            self.on_disk(false);
            pace.waited(self.ctx, began.elapsed(), self.real_disk);
            if let Some(end) = done? {
                return Ok(Some(end));
            }
        }
        if self.writing.is_none() {
            self.send();
        }
        Ok(None)
    }

    /// Everything to the disk, waiting for it (counted as a wait for the disk in `pace`).
    /// `Some(end)`: the segment is complete.
    async fn finish(&mut self, pace: &mut Pace) -> Result<Option<u64>, Error> {
        let began = std::time::Instant::now();
        self.real_disk = Duration::ZERO;
        self.close();
        self.on_disk(true);
        let mut end = None;
        let done = loop {
            match self.wait().await {
                Ok(e) => end = e.or(end),
                Err(e) => break Err(e),
            }
            if self.queue.is_empty() {
                break Ok(end);
            }
            self.send();
        };
        self.on_disk(false);
        pace.waited(self.ctx, began.elapsed(), self.real_disk);
        done
    }

    /// The connection stands still for the disk, or is back from it: meanwhile it reads
    /// nothing, and isn't found silent for it (`Planner::disk_wait`).
    fn on_disk(&self, waiting: bool) {
        self.ctx
            .shared
            .with_planner(|p| p.disk_wait(self.id, waiting));
    }

    /// `buf` joins the queue.
    fn close(&mut self) {
        self.closed_at = std::time::Instant::now();
        if !self.buf.is_empty() {
            let batch = std::mem::take(&mut self.buf);
            debug_assert_eq!(batch.capacity(), BATCH, "a batch never grows");
            self.queued += batch.len() as u64;
            self.queue.push_back(batch);
        }
    }

    /// Start writing the queue's first batches, up to `WRITE_MAX` and half the connection's
    /// share of the memory (nothing else is being written): the other half takes what arrives
    /// meanwhile. Small writes keep the waits for a disk that sets the pace short and even. The
    /// batches go to the disk as they are, one after the other (no copy joins them).
    fn send(&mut self) {
        debug_assert!(self.writing.is_none());
        let most = WRITE_MAX.min((hold_cap(self.ctx) / 2) as usize);
        let mut batches = Vec::new();
        let mut n = 0;
        while let Some(next) = self.queue.front()
            && (batches.is_empty() || n + next.len() <= most)
        {
            n += next.len();
            batches.extend(self.queue.pop_front());
        }
        if batches.is_empty() {
            return;
        }
        let n = n as u64;
        self.queued -= n;
        let count = batches.len();
        let (file, at) = (self.ctx.file.clone(), self.pos);
        let slow = self.ctx.opts.slow_disk.clone();
        let task = tokio::task::spawn_blocking(move || {
            let write = || write_batches(&file, at, &batches);
            let (done, real) = match slow {
                Some(disk) => disk.write(n, || on_real_disk(write)),
                None => (write(), Duration::ZERO),
            };
            (done.map(|()| batches), real)
        });
        self.writing = Some(Writing {
            task,
            bytes: n,
            batches: count,
        });
    }

    /// Wait for the write under way and commit it. `Some(end)`: the segment is complete.
    async fn wait(&mut self) -> Result<Option<u64>, Error> {
        let Some(Writing { task, bytes: n, .. }) = self.writing.take() else {
            return Ok(None);
        };
        let (written, real) = task.await.expect("writer panicked");
        self.real_disk += real;
        self.ctx.shared.held.fetch_sub(n, Ordering::Relaxed);
        // The written batches, emptied, take the next bytes (a few, within the connection's
        // share with what it holds; the rest are freed).
        let cap = hold_cap(self.ctx);
        for mut batch in written? {
            let kept = self.in_memory() + ((self.spare.len() + 1) * BATCH) as u64;
            if self.spare.len() < SPARE_MAX && kept <= cap {
                batch.clear();
                self.spare.push(batch);
            }
        }
        self.pos += n;
        self.ctx.shared.received(self.id, n);
        Ok(self
            .ctx
            .shared
            .with_planner(|p| p.commit(self.id, self.pos)))
    }
}

impl Drop for Writer<'_> {
    /// Bytes that will never be written (an error ended the connection) are no longer held.
    fn drop(&mut self) {
        let left = self.pending();
        self.ctx.shared.held.fetch_sub(left, Ordering::Relaxed);
    }
}

/// How much memory a connection may fill while the disk takes its writes (`hold_budget`, shared
/// by the connections this download may open), counted as `Writer::in_memory` counts it: two
/// batches at least, one written and one filling.
fn hold_cap(ctx: &Ctx) -> u64 {
    let connections = ctx
        .shared
        .wanted
        .get()
        .unwrap_or_else(|| ctx.opts.connections());
    (hold_budget(&ctx.shared) / u64::from(connections.max(1))).max(2 * BATCH as u64)
}

/// What the connections of a download may hold in memory now (#2449): the ceiling while a flush
/// holds every write (what arrives meanwhile is what the disk is behind by, and the flush only
/// starts when the ceiling covers it, `Synced::fits`), `HOLD_STEADY` otherwise.
fn hold_budget(shared: &Shared) -> u64 {
    budget(
        shared.ceiling.load(Ordering::Relaxed),
        shared.flushing.load(Ordering::Relaxed),
    )
}

/// `hold_budget` with the ceiling `ceiling`, a flush running or not.
fn budget(ceiling: u64, flushing: bool) -> u64 {
    if flushing {
        ceiling
    } else {
        ceiling.min(HOLD_STEADY)
    }
}

/// The most a download holds in memory (during a flush), `free` being the memory the computer
/// has free (`crate::ram`, `None` when the system can't say): `HOLD_MAX`, or `FREE_SHARE` of
/// what is free when that is less, never under `HOLD_STEADY`.
fn hold_ceiling(free: Option<u64>) -> u64 {
    free.map_or(HOLD_MAX, |f| (f / FREE_SHARE).clamp(HOLD_STEADY, HOLD_MAX))
}

/// The memory a connection's bytes not yet written take: `writing` batches on their way to the
/// disk, `queued` ones waiting, and `filling`, the capacity of the one filling.
fn in_memory(writing: usize, queued: usize, filling: usize) -> u64 {
    ((writing + queued) * BATCH + filling) as u64
}

/// One response's pace (`receive`): where a connection's speed comes from, for the list and for
/// the slow check alike.
struct Pace {
    started: std::time::Instant,
    received: u64,
    /// The time the connection stood still for the disk (`Writer`): it wasn't reading the
    /// network then.
    on_disk: Duration,
}

impl Pace {
    fn new() -> Self {
        Pace::since(std::time::Instant::now())
    }

    /// A response whose bytes have been coming since `started`: its answer, when its body is
    /// read only later (the probe's, `Ctx::probe_answered`).
    fn since(started: std::time::Instant) -> Self {
        Pace {
            started,
            received: 0,
            on_disk: Duration::ZERO,
        }
    }

    /// Bytes/s since the response began, every second counted: what the connection brought.
    /// The bytes the system kept for it while it stood still for the disk count over all the
    /// time they took to come, so reading them in a burst afterwards is not speed (#782).
    fn speed(&self) -> u64 {
        rate(self.received, self.started.elapsed())
    }

    /// The time spent reading the network.
    fn on_net(&self) -> Duration {
        self.started.elapsed().saturating_sub(self.on_disk)
    }

    /// Bytes/s while reading the network: for the slow check, so a wait for the disk never
    /// counts against a connection (#361). The burst after a wait makes it read high, which
    /// can keep a connection, never shed one.
    fn net_speed(&self) -> u64 {
        rate(self.received, self.on_net())
    }

    /// The connection stood still `d` for the disk; a long wait tells the others (`disk_held`).
    /// What the machine's own disk took of it under the disk model (`real`, `on_real_disk`) is
    /// time off the network all the same, but it doesn't say the modelled disk sets the pace.
    fn waited(&mut self, ctx: &Ctx, d: Duration, real: Duration) {
        self.on_disk += d;
        if d.saturating_sub(real) >= DISK_HELD {
            *ctx.shared.disk_held.lock().unwrap() = Some(std::time::Instant::now());
        }
    }
}

/// `bytes` over `d`, bytes/s (`u64::MAX` for no time at all: nothing is slower than that).
fn rate(bytes: u64, d: Duration) -> u64 {
    let secs = d.as_secs_f64();
    if secs > 0.0 {
        (bytes as f64 / secs) as u64
    } else {
        u64::MAX
    }
}

/// Remember the speed of a response that ran long enough (`BEST_AFTER`, 256 KiB) to say what
/// this server can do over one connection, and what the connections bring together.
fn note_best(ctx: &Ctx, pace: &Pace) {
    if let Some(speed) = yardstick(pace.received, pace.started.elapsed()) {
        ctx.shared.best_speed.fetch_max(speed, Ordering::Relaxed);
    }
    note_link(&ctx.shared);
}

/// Whether slow and stalled connections are acted on (`Options::shed_slow`; `should_shed`, a
/// stall in `receive`). Never while a speed limit makes connections slow on purpose, nor under
/// `request_cap`: each request ends soon by itself, and the server's pace varies from one to the
/// next (YouTube's, #769: reconnecting cost more than it won).
fn minds_slowness(ctx: &Ctx) -> bool {
    let limited = ctx.shared.limiter.get().is_some()
        || ctx.opts.global.as_ref().is_some_and(|g| g.get().is_some());
    ctx.opts.shed_slow && !limited && ctx.opts.cap().is_none()
}

/// What a download's connections receive together, window by window (`LINK_WINDOW`).
#[derive(Debug, Default)]
struct LinkMeter {
    /// Where the window under way began: when, and the bytes received by then.
    since: Option<(std::time::Instant, u64)>,
    /// The most the connections brought together in one window, bytes/s.
    best: u64,
}

/// Close the link's window once it is `LINK_WINDOW` old, and keep its speed if it is the best.
/// Not a window in which a connection stood still for the disk (`disk_held`), nor the one after:
/// what the system kept for the connections meanwhile came in a burst once the disk let them
/// read again, faster than the link (#782).
fn note_link(shared: &Shared) {
    let now = std::time::Instant::now();
    let total = shared.received.load(Ordering::Relaxed);
    let held = *shared.disk_held.lock().unwrap();
    let mut m = shared.link.lock().unwrap();
    let Some((since, then)) = m.since else {
        m.since = Some((now, total));
        return;
    };
    let took = now.saturating_duration_since(since);
    if took < LINK_WINDOW {
        return;
    }
    let disk = held.is_some_and(|t| now.saturating_duration_since(t) < took + LINK_WINDOW);
    if !disk {
        m.best = m.best.max(rate(total.saturating_sub(then), took));
    }
    m.since = Some((now, total));
}

/// What one connection of this download can do, the bar `too_slow` measures connections
/// against: the best speed one connection sustained (`one`), but never more than its share of
/// the best the connections brought together (`link`) among the `receiving` ones. A first
/// connection alone on the line takes all of it, and once the others join each gets a part:
/// measured against that first speed every one of them read as slow, and they were reconnected
/// together every few seconds, a dip in the speed each time (#896, found by mhmdeve). Where each
/// connection has a speed of its own (a server that caps each one), the share is above it and
/// the bar stays that speed.
///
/// The link carried at least what one connection brought (`one`), so it is never measured at
/// less: the windows in which a connection stood still for the disk don't count (`note_link`),
/// and when the disk set the pace through every window of a download's fast part, the first
/// window that counted was its end's, where only the crawling connections were left. The link
/// then read a few KB/s, the bar their own pace, and a crawling connection held a last piece
/// too small to split for a minute instead of reconnecting (seen on busy test machines).
fn shed_bar(one: u64, link: u64, receiving: usize) -> u64 {
    if link == 0 {
        return one;
    }
    one.min(link.max(one) / receiving.max(1) as u64)
}

/// The speed a response of `received` bytes in `elapsed` (all of its time, the disk's waits
/// too) sets as what one connection can do, if it says so yet. Over all its time, never its
/// time on the network only: a connection that stood still for the disk reads what the system
/// kept for it meanwhile in a few milliseconds, and that burst once raised the bar so high
/// that every connection fell under it and was shed, all at once (#782).
fn yardstick(received: u64, elapsed: Duration) -> Option<u64> {
    (received >= 256 * 1024 && elapsed >= BEST_AFTER).then(|| rate(received, elapsed))
}

/// Whether a connection stood still for the disk within `SHED_GRACE` (`disk_held`): the disk sets
/// the pace, and a connection silent meanwhile isn't stalled on the network. Once a backlog is
/// held to `HOLD_STEADY` again after a flush (#2449), connections write it out while they claim
/// little, the others receive, and #2400's stall check reconnected them (1 or 2 in
/// `a_slow_disk_does_not_stop_the_transfer`, and the disk model's downloads stood still).
fn disk_sets_the_pace(ctx: &Ctx) -> bool {
    ctx.shared
        .disk_held
        .lock()
        .unwrap()
        .is_some_and(|t| t.elapsed() < SHED_GRACE)
}

/// Whether connection `id` should reconnect (`too_slow`), its next byte `at`; never unless
/// `minds_slowness`.
fn should_shed(ctx: &Ctx, id: WorkerId, pace: &Pace, at: u64) -> bool {
    if !minds_slowness(ctx) {
        return false;
    }
    let held = ctx.shared.disk_held.lock().unwrap().map(|t| t.elapsed());
    let one = ctx.shared.best_speed.load(Ordering::Relaxed);
    let link = ctx.shared.link.lock().unwrap().best;
    let (left, receiving) = ctx
        .shared
        .with_planner(|p| (p.room(id, at).unwrap_or(0), p.receiving_workers()));
    too_slow(
        pace.net_speed(),
        pace.on_net(),
        shed_bar(one, link, receiving),
        left,
        held,
    )
}

/// A connection at `speed` over `on_net` of reading the network, with `left` bytes of its
/// segment ahead, is slow enough to reconnect: far slower than `best`, what one connection of
/// this download can do (`shed_bar`; comparing with the others now fails once they are all
/// stuck on slow paths),
/// with a lot left at its pace. Not while the disk sets the pace (`held`: a connection last
/// stood still for it that long ago, #782): the connections' speeds then say what the disk
/// lets through, a new connection would wait for the same disk, and the ones that waited
/// restart slowly (their sender saw a closed window).
fn too_slow(speed: u64, on_net: Duration, best: u64, left: u64, held: Option<Duration>) -> bool {
    if on_net < SHED_GRACE || held.is_some_and(|ago| ago < SHED_GRACE) {
        return false;
    }
    speed.saturating_mul(SHED_RATIO) < best
        && left as f64 / speed.max(1) as f64 > SHED_LEFT.as_secs_f64()
}

/// Servers without range support: one connection, written in order. Returns the size.
///
/// An answer that says no length ends where it is on [`Download::keep`] (#1780), its last
/// chunk received written first: what arrived is the file.
async fn single_stream(
    mut body: Body,
    file: &Arc<File>,
    shared: &Arc<Shared>,
    global: Option<&Limiter>,
    cancel: &CancellationToken,
) -> Result<u64, Error> {
    shared.conn(0, |c| c.status = ConnStatus::Receiving);
    let expected = body.len();
    let endless = expected.is_none();
    let mut pos = 0u64;
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            _ = shared.keep.cancelled(), if endless => {
                // Nothing arrived yet (`Download::keep` asks only once something has): nothing
                // to keep, stopped as Pause stops it.
                if pos == 0 {
                    return Err(Error::Cancelled);
                }
                shared.kept.store(true, Ordering::Relaxed);
                shared.event(format!("Stopped and kept what arrived: {}", disk::human(pos)));
                break;
            }
            n = body.chunk() => n,
        };
        let Some(chunk) = next? else { break };
        // Stop ends a limiter's wait too (under a low limit it is seconds long); so does Stop
        // and keep, the chunk received still written.
        let paid = async {
            shared.limiter.acquire(chunk.len() as u64).await;
            if let Some(g) = global {
                g.acquire(chunk.len() as u64).await;
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            _ = shared.keep.cancelled(), if endless => {}
            _ = paid => {}
        }
        let (f, at, n) = (file.clone(), pos, chunk.len() as u64);
        tokio::task::spawn_blocking(move || write_all_at(&f, at, &chunk))
            .await
            .expect("writer panicked")?;
        pos += n;
        let mut v = shared.view.lock().unwrap();
        v.downloaded = pos;
        if let Some(c) = v.connections.first_mut() {
            c.downloaded = pos;
        }
    }
    if expected.is_some_and(|e| e != pos) {
        return Err(Error::ShortBody);
    }
    shared.conn(0, ConnView::finish);
    Ok(pos)
}

fn read_at(file: &File, mut at: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let mut got = 0;
    while got < len {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, &mut buf[got..], at)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, &mut buf[got..], at)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        got += n;
        at += n as u64;
    }
    Ok(buf)
}

/// `batches` one after the other into `file` from `at`.
fn write_batches(file: &File, mut at: u64, batches: &[Vec<u8>]) -> io::Result<()> {
    for b in batches {
        write_all_at(file, at, b)?;
        at += b.len() as u64;
    }
    Ok(())
}

fn write_all_at(file: &File, mut at: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, data, at)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, data, at)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        at += n as u64;
        data = &data[n..];
    }
    Ok(())
}

/// `Content-Range: bytes a-b/total` → `(a, b, total)`; `total` is `None` for `*`.
pub(crate) fn parse_content_range(h: &HeaderMap) -> Result<(u64, u64, Option<u64>), Error> {
    let raw = h
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let bad = || Error::BadRange(raw.to_owned());
    let rest = raw.strip_prefix("bytes ").ok_or_else(bad)?;
    let (range, total) = rest.split_once('/').ok_or_else(bad)?;
    let (a, b) = range.split_once('-').ok_or_else(bad)?;
    let a = a.trim().parse().map_err(|_| bad())?;
    let b = b.trim().parse().map_err(|_| bad())?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().map_err(|_| bad())?),
    };
    Ok((a, b, total))
}

/// `Retry-After`: delay in seconds, or an HTTP date.
pub(crate) fn retry_after(h: &HeaderMap) -> Option<Duration> {
    let v = h.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = httpdate::parse_http_date(v).ok()?;
    Some(
        when.duration_since(std::time::SystemTime::now())
            .unwrap_or_default(),
    )
}

pub(crate) async fn cancellable<T>(
    cancel: &CancellationToken,
    fut: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::select! {
        _ = cancel.cancelled() => Err(Error::Cancelled),
        r = fut => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2935: the page a download is renewed from is asked once even when it is both the
    /// browser's tab and the Referer; the page (another host) never gets the file's
    /// Authorization, and a new link back on the file's host keeps it.
    #[test]
    fn a_page_is_asked_once_and_credentials_stay_with_their_host() {
        let page = Url::parse("https://www.example.com/watch/1").unwrap();
        let opts = Options {
            page: Some(page.clone()),
            ..Default::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::REFERER, page.as_str().parse().unwrap());
        headers.insert(header::AUTHORIZATION, "Bearer x".parse().unwrap());
        assert_eq!(pages_of(&opts, &headers), vec![page.clone()]);
        // A Referer sent cut (`headers_at_end`): its page is still the one asked.
        let cut = Options {
            referer_page: Some(page.clone()),
            ..Default::default()
        };
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://www.example.com/"),
        );
        assert_eq!(pages_of(&cut, &headers), vec![page.clone()]);
        let old = Url::parse("https://files.example.net/f/Film.mkv?token=old").unwrap();
        let link = Url::parse("https://files.example.net/f/Film.mkv?token=new").unwrap();
        assert!(!scoped_headers(&headers, &old, &page).contains_key(header::AUTHORIZATION));
        assert!(scoped_headers(&headers, &old, &link).contains_key(header::AUTHORIZATION));
    }

    /// A form's first post isn't held back; each repost waits twice as long as the one before,
    /// and never longer than a page's own wait may be (#1593).
    #[test]
    fn a_forms_reposts_wait_longer_each_time() {
        let pauses: Vec<u64> = (0..MAX_FORM_POSTS)
            .map(|posts| form_repost_pause(posts).as_millis() as u64)
            .collect();
        assert_eq!(pauses, [0, 500, 1000, 2000, 4000]);
        assert!(form_repost_pause(MAX_FORM_POSTS - 1) <= PAGE_WAIT);
    }

    #[test]
    fn pages_lead_on_as_browsers_read_them() {
        let base = Url::parse("https://site.test/download/abc").unwrap();
        let at = |v: &str| refresh_target(v, &base).map(|(d, u)| (d.as_secs(), u.to_string()));
        assert_eq!(
            at("0; url=https://cdn.test/f.zip"),
            Some((0, "https://cdn.test/f.zip".into()))
        );
        assert_eq!(
            at("5;URL='/get/f.zip'"),
            Some((5, "https://site.test/get/f.zip".into()))
        );
        assert_eq!(
            at("3, next?a=1&amp;b=2"),
            Some((3, "https://site.test/download/next?a=1&b=2".into()))
        );
        // The wait is capped; a page that reloads itself, or leads off the web, is the answer.
        assert_eq!(at("600; url=/x").map(|a| a.0), Some(PAGE_WAIT.as_secs()));
        assert_eq!(at("30"), None);
        assert_eq!(at("0; url=abc#top"), None);
        assert_eq!(at("0; url=javascript:alert(1)"), None);
        assert_eq!(at("soon; url=/x"), None);

        let page = |html: &str| meta_refresh(html.as_bytes(), &base).map(|(_, u)| u.to_string());
        assert_eq!(
            page(r#"<html><META HTTP-EQUIV="Refresh" CONTENT="0;URL=/file.zip"></html>"#),
            Some("https://site.test/file.zip".into())
        );
        assert_eq!(
            page("<meta content='2; url=https://cdn.test/a.bin' http-equiv=refresh>"),
            Some("https://cdn.test/a.bin".into())
        );
        // Other meta tags, and attribute names inside others, don't count.
        assert_eq!(
            page(
                r#"<meta name="description" content="0; url=/x"><meta data-http-equiv="refresh" content="0; url=/y">"#
            ),
            None
        );
        assert_eq!(page("<p>window.location = '/x'</p>"), None);
    }

    #[test]
    fn a_pages_cookies_go_on_with_it() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=1; session=old"));
        let mut set = HeaderMap::new();
        set.append(
            header::SET_COOKIE,
            HeaderValue::from_static("session=new; Path=/; HttpOnly"),
        );
        set.append(
            header::SET_COOKIE,
            HeaderValue::from_static("xsrf=t; Secure"),
        );
        add_cookies(&mut h, &set_cookies(&set));
        assert_eq!(
            header_str(&h, header::COOKIE),
            Some("a=1; session=new; xsrf=t")
        );
    }

    /// #782: a flush is started only when it should be over well before the connections run
    /// out of memory: on a disk that keeps up, as often as the file grows; on one that falls
    /// behind (each flush writes all that came since the last), not while it can't keep up.
    #[test]
    fn a_flush_starts_only_when_it_should_be_short() {
        let s = Duration::from_secs;
        let at = |took, covered| Synced {
            at: std::time::Instant::now(),
            bytes: 0,
            took,
            covered,
        };
        let (gb, mb) = (1u64 << 30, 1u64 << 20);
        // A disk that keeps up: 0.1 s to write 2 s of 115 MB/s. Every tick once 64 MiB came.
        let fast = at(Duration::from_millis(100), 230 * mb);
        assert!(fast.due(230 * mb, 45 * gb, s(2), HOLD_MAX));
        assert!(!fast.due(32 * mb, 45 * gb, s(2), HOLD_MAX));
        // Few bytes: at the latest after SYNC_EVERY.
        assert!(fast.due(32 * mb, 45 * gb, s(30), HOLD_MAX));
        // A hard disk behind the network: 2 s to write what 2 s of 115 MB/s left in the cache.
        // The next would take as long again, more than 256 MiB at that pace (2.3 s) covers with
        // room to spare, and every second waited makes it worse.
        let behind = at(s(2), 230 * mb);
        assert!(!behind.due(230 * mb, 45 * gb, s(2), HOLD_MAX));
        assert!(!behind.due(gb, 45 * gb, s(9), HOLD_MAX));
        assert!(!behind.due(7 * gb, 45 * gb, s(60), HOLD_MAX));
        // The same disk once the download has slowed to 10 MB/s: a flush fits again.
        assert!(behind.due(70 * mb, 45 * gb, s(7), HOLD_MAX));
        // 0.5.2's spacing (nine times the last flush) let them grow: 2 s, then 18 s later 18 s.
        assert_eq!(behind.expected(9 * 230 * mb), s(18));
        // The memory full of what waits for the disk (one that sets the pace): not even on
        // the fast disk.
        assert!(!fast.due(230 * mb, 45 * gb, s(2), 0));
        // A flush that takes 1.5 s whatever it writes (#361's test disk), here after 100 ms of
        // 115 MB/s: not again.
        assert!(!at(Duration::from_millis(1500), 11 * mb).due(gb, gb, s(5), HOLD_MAX));
        // Right after a flush of 0.8 s for 48 MiB, the 80 MiB that came meanwhile (the memory
        // keeps them while it holds the writes) reach the cache at once: the next flush has them
        // to write, 1.3 s at that pace, too long for the 210 MiB of memory left. Counted by
        // the 0.16 s since, it was expected to take 0.3 s; it took 2.1 s, and on GitHub's macOS
        // runners 3 s, the transfer stopped for 1.4 s of it.
        let after_one = at(Duration::from_millis(800), 48 * mb);
        assert!(!after_one.due(80 * mb, 768 * mb, Duration::from_millis(155), 210 * mb));
        // Once the download has slowed enough for it to fit, it is due again.
        assert!(after_one.due(80 * mb, 768 * mb, s(4), 210 * mb));
    }

    /// #518: when the forced save at the start (no connection writing yet) takes 0.5 s on a busy
    /// disk, the first save of progress still comes at the first tick.
    #[test]
    fn a_forced_save_does_not_push_the_next_back() {
        let at = |took| Synced {
            at: std::time::Instant::now(),
            bytes: 0,
            took,
            // 1 ms of 24 MB/s.
            covered: 24 << 10,
        };
        let (slow, tick) = (Duration::from_millis(500), Duration::from_secs(2));
        assert!(at(forced_gap(true, slow)).due(15 << 20, 24 << 20, tick, HOLD_MAX));
        // A save during the transfer does count: 0.5 s for 1 ms of data is a disk far behind.
        assert!(!at(forced_gap(false, slow)).due(15 << 20, 24 << 20, tick, HOLD_MAX));
    }

    /// #1633: before any progress flush has run, `Synced` guesses a hard disk's speed rather than
    /// no time at all. An on-time first tick (up to 2 s of a 1 Gbit/s link) still flushes and
    /// measures the real disk; a late one (the saver held up for seconds on a busy disk while
    /// hundreds of megabytes piled up) does not flush the whole cache at once, nor does any tick
    /// once the connections' memory is full.
    #[test]
    fn a_late_first_flush_does_not_hold_the_whole_cache() {
        let (gb, mb) = (1u64 << 30, 1u64 << 20);
        let s = Duration::from_secs;
        let fresh = Synced {
            at: std::time::Instant::now(),
            bytes: 0,
            took: Duration::ZERO,
            covered: 0,
        };
        // On time: 64 MiB in 0.4 s at 160 MiB/s, or 2 s of a 1 Gbit/s link (230 MiB).
        assert!(fresh.due(64 * mb, gb, Duration::from_millis(400), HOLD_MAX));
        assert!(fresh.due(230 * mb, 45 * gb, s(2), HOLD_MAX));
        // #1633: 8.6 s in (the start-up state's fsync waited on a busy disk), 660 MiB waiting.
        assert!(!fresh.due(660 * mb, 45 * gb, Duration::from_millis(8600), HOLD_MAX));
        // Also when the forced save at the start flushed a first batch (`forced_gap` leaves `took`
        // at zero while `covered` is non-zero).
        let after_forced = Synced {
            covered: 256 << 10,
            ..fresh
        };
        assert!(!after_forced.due(660 * mb, 45 * gb, Duration::from_millis(8600), HOLD_MAX));
        // Once the download slows down enough for those 660 MiB to fit in memory, it flushes.
        assert!(fresh.due(660 * mb, 45 * gb, s(66), HOLD_MAX));
        // With the connections' memory full (a disk that already sets the pace), not even the
        // first flush starts.
        assert!(!fresh.due(64 * mb, 45 * gb, s(2), 0));
        // When writing the initial state took 5 s on a busy disk, a first flush on a ~40 MiB/s
        // link still has HOLD_MAX free (185–228 MiB in 5.1 s), so counting only new bytes at
        // 150 MiB/s makes it look cheap (~1.2–1.5 s) even though the disk's ~5 s backlog runs
        // before it. With the initial sync duration included, both skip, and flush once slower.
        let busy_start = Synced {
            took: s(5),
            ..fresh
        };
        assert!(!busy_start.due(185 * mb, gb, Duration::from_millis(5100), HOLD_MAX));
        assert!(!busy_start.due(228 * mb, gb, Duration::from_millis(5100), HOLD_MAX));
        assert!(busy_start.due(185 * mb, gb, s(15), HOLD_MAX));
        // A brief start-up state save (#518: 500 ms) adds only those 500 ms flat, not scaled
        // by a tiny forced-save byte count, so a normal first tick still flushes.
        let brief_start = Synced {
            took: Duration::from_millis(500),
            ..fresh
        };
        assert!(brief_start.due(15 * mb, 24 * mb, s(2), HOLD_MAX));
    }

    /// #1633, the busy start on a link no faster than the disk, timed on the test disk's own
    /// clock: 240 MiB already queued on a 48 MiB/s disk, then the saver as `segmented` runs it
    /// (the start-up state's sync, then a check every 100 ms) while the connections write at
    /// `pace`. Whatever the pace and however long the download took to start, a flush during the
    /// transfer starts only when the connections' memory covers it with room to spare: what the
    /// rule lets through holds the writes for at most three quarters of what `HOLD_MAX` lasts.
    ///
    /// The end-to-end test (`a_busy_disk_at_the_start_does_not_stop_the_transfer`) once counted
    /// the flushes for this, which held only at the pace and start it was written for: on
    /// GitHub's macOS runner the link gave 30 MiB/s, the memory lasted 8.5 s, and a flush of
    /// 2.4 s rightly ran in the middle (nothing stood still for more than 29 ms).
    #[test]
    fn a_busy_start_flushes_only_what_the_memory_covers() {
        use crate::slowdisk::{Clock, SlowDisk};
        let mib = 1u64 << 20;
        let ms = Duration::from_millis;
        let (size, tick) = (512 * mib, ms(100));
        // How long the memory lasts at `pace`, and the bytes that come in `d` at it.
        let lasts = |pace: u64| Duration::from_secs_f64(HOLD_MAX as f64 / pace as f64);
        let bytes_in = |pace: u64, d: Duration| (pace as f64 * d.as_secs_f64()) as u64;
        // The first flush during the transfer, if any: when (from the request), and how long it
        // held the writes.
        let first_flush = |pace: u64, start: Duration| -> Option<(Duration, Duration)> {
            let now = std::time::Instant::now();
            let clock = Clock::Manual(std::sync::Arc::new(std::sync::Mutex::new(now)));
            let disk = SlowDisk::with_clock(48 * mib, 256 * mib, Duration::ZERO, clock.clone());
            disk.write(240 * mib, || ());
            // The request and the part file, before `segmented` starts; the disk writes on.
            clock.sleep(start);
            let began = clock.now();
            disk.sync(|| ());
            let took = clock.now() - began;
            // The connections received meanwhile, queued behind what came before them.
            let mut bytes = bytes_in(pace, took).min(size);
            disk.write(bytes, || ());
            let synced = Synced {
                at: now,
                bytes: 0,
                took,
                covered: 0,
            };
            let mut elapsed = took;
            while bytes < size {
                clock.sleep(tick);
                elapsed += tick;
                let got = bytes_in(pace, tick).min(size - bytes);
                disk.write(got, || ());
                bytes += got;
                // A link no faster than the disk never fills the cache: no write waits, and the
                // connections hold nothing in memory (`room` is all of it).
                assert_eq!(disk.stats().writes_waited, 0);
                if synced.due(bytes, size, elapsed, HOLD_MAX) {
                    disk.flush(true, || ());
                    return Some((start + elapsed, disk.stats().holds[0]));
                }
            }
            None
        };
        for pace in [8, 16, 24, 30, 36, 40, 44, 46, 48].map(|p| p * mib) {
            for start in [0, 250, 500, 1000, 1500, 2000, 3000, 5000].map(ms) {
                if let Some((at, held)) = first_flush(pace, start) {
                    assert!(
                        held <= lasts(pace).mul_f64(0.75),
                        "{} MiB/s, started after {start:?}: a flush at {at:?} held the writes \
                         {held:?}, the memory lasts {:?}",
                        pace / mib,
                        lasts(pace)
                    );
                }
            }
        }
        // At the end-to-end test's pace (8 connections of 6 MiB/s, as fast as the disk) and a
        // prompt start, no flush during the transfer: the 5 s backlog ahead of it never fits.
        assert_eq!(first_flush(48 * mib, Duration::ZERO), None);
        assert_eq!(first_flush(46 * mib, ms(250)), None);
        // At the 30 MiB/s macOS's runner gave, one does, and it fits.
        let (_, held) = first_flush(30 * mib, ms(250)).expect("a flush during the transfer");
        assert!(held < lasts(30 * mib) / 2, "{held:?}");
    }

    /// #782: what the slow check makes of connections that wait for the disk. A connection
    /// stood still 8 s for the disk, 2 MiB into its response, then read the 30 MiB the system
    /// kept for it in 50 ms. Over its time on the network that is 128 MiB/s, which made every
    /// connection of a 1 Gbit/s link (14 MiB/s each) four times slower than the best: all of
    /// them were shed, at once. Over all its time it is what the link gave it.
    #[test]
    fn waiting_for_the_disk_never_makes_a_connection_slow() {
        let mb = 1u64 << 20;
        let (on_net, waited) = (Duration::from_millis(250), Duration::from_secs(8));
        let burst = yardstick(32 * mb, on_net + waited).unwrap();
        assert!(burst < 14 * mb, "{burst}");
        let link = 14 * mb;
        let left = 1 << 30;
        let three = Duration::from_secs(3);
        // Against the burst's speed over its network time alone, a connection doing what the
        // link gives would be shed (0.5.2); against the honest yardstick it isn't.
        assert!(too_slow(link, three, rate(32 * mb, on_net), left, None));
        assert!(!too_slow(link, three, burst.max(link), left, None));
        // A connection that itself waited for the disk: its speed leaves the waits out (8 s
        // waited of 10 s, 28 MiB: 14 MiB/s over the 2 s it read).
        assert_eq!(rate(28 * mb, Duration::from_secs(2)), link);
        // A connection really slow on its path (1 MiB/s) is still shed, the disk keeping up...
        assert!(too_slow(mb, three, link, left, None));
        assert!(too_slow(
            mb,
            three,
            link,
            left,
            Some(Duration::from_secs(5))
        ));
        // ...but not while the disk sets the pace: a connection stood still for it 1 s ago.
        assert!(!too_slow(
            mb,
            three,
            link,
            left,
            Some(Duration::from_secs(1))
        ));
        // Nor before it read the network for SHED_GRACE, nor with little left.
        assert!(!too_slow(mb, Duration::from_secs(1), link, left, None));
        assert!(!too_slow(mb, three, link, mb, None));
        // A response says what a connection can do only once it ran BEST_AFTER (0.1 s).
        assert_eq!(yardstick(32 * mb, Duration::from_millis(50)), None);
        assert_eq!(yardstick(100 << 10, Duration::from_secs(2)), None);
    }

    /// #896: a line of 8 MiB/s that the first connection had to itself before the others
    /// opened. Shared by 8, each gets 1 MiB/s: against the first one's speed every one of them
    /// was slow; against its share of the line none is, and one that crawls still is.
    #[test]
    fn connections_sharing_a_line_are_measured_against_their_share() {
        let mb = 1u64 << 20;
        let (left, three) = (1 << 30, Duration::from_secs(3));
        let (first, line) = (8 * mb, 8 * mb);
        assert!(too_slow(mb, three, first, left, None), "the old bar");
        let bar = shed_bar(first, line, 8);
        assert_eq!(bar, mb);
        assert!(!too_slow(mb, three, bar, left, None));
        assert!(too_slow(64 << 10, three, bar, left, None), "a crawling one");
        // A server that caps each connection (2 MiB/s each, 16 MiB/s for 8): the share is
        // above what one connection does, so the bar stays that, with 8 receiving or 2.
        assert_eq!(shed_bar(2 * mb, 16 * mb, 8), 2 * mb);
        assert_eq!(shed_bar(2 * mb, 16 * mb, 2), 2 * mb);
        // Nothing measured together yet: the one connection's best.
        assert_eq!(shed_bar(first, 0, 8), first);
        // Only the end measured together, three connections crawling at 1 KiB/s once the others
        // were done (the disk set the pace before): the line still carried what the first one
        // brought, and the crawling ones are still slow against it.
        let crawl = 1 << 10;
        assert_eq!(shed_bar(first, 3 * crawl, 1), first);
        assert_eq!(shed_bar(first, 3 * crawl, 3), first / 3);
        let end = shed_bar(first, 3 * crawl, 1);
        assert!(too_slow(crawl, three, end, 62 << 10, None), "a last piece");
    }

    /// #2449: a download holds the most memory for its disk only while a flush holds the writes,
    /// and never more than its share of the memory the computer has free.
    #[test]
    fn memory_for_the_disk_follows_the_flush_and_the_free_memory() {
        let mib = 1u64 << 20;
        // Plenty free (or the system can't say): the full ceiling.
        assert_eq!(hold_ceiling(None), HOLD_MAX);
        assert_eq!(hold_ceiling(Some(16 << 30)), HOLD_MAX);
        // 1 GiB free: an eighth of it.
        assert_eq!(hold_ceiling(Some(1 << 30)), 128 * mib);
        // Almost nothing free: what a download needs between flushes, no less.
        assert_eq!(hold_ceiling(Some(64 * mib)), HOLD_STEADY);
        // Between flushes, `HOLD_STEADY` whatever the ceiling; during one, the ceiling.
        assert_eq!(budget(HOLD_MAX, false), HOLD_STEADY);
        assert_eq!(budget(HOLD_MAX, true), HOLD_MAX);
        assert_eq!(budget(128 * mib, true), 128 * mib);
        assert_eq!(budget(HOLD_STEADY, true), HOLD_STEADY);
    }

    #[test]
    fn flush_step_scales_with_the_file() {
        assert_eq!(sync_bytes(24 << 20), 3 << 19);
        assert_eq!(sync_bytes(100 << 10), 1 << 20);
        assert_eq!(sync_bytes(10 << 30), 64 << 20);
    }

    #[test]
    fn connections_stay_in_range() {
        let with = |n| Options {
            max_connections: n,
            ..Options::default()
        };
        assert_eq!(with(0).connections(), 1);
        assert_eq!(with(100).connections(), 100);
        assert_eq!(with(5000).connections(), MAX_CONNECTIONS_UNLOCKED);
    }

    #[tokio::test]
    async fn network_errors_read_plainly() {
        // Nothing listens on port 1.
        let e = reqwest::get("http://127.0.0.1:1/f.bin?token=secret")
            .await
            .unwrap_err();
        let msg = Error::from(e).to_string();
        // #2730: the server by name and what it did, not "cannot connect to the server"; never
        // the path or query (a signed link's token).
        assert!(
            msg.starts_with("127.0.0.1:1 refused the connection ("),
            "{msg}"
        );
        assert!(
            !msg.contains("os error") && !msg.contains("token") && !msg.contains("f.bin"),
            "{msg}"
        );
    }

    #[test]
    fn retry_after_seconds_or_date() {
        let mut h = HeaderMap::new();
        h.insert(header::RETRY_AFTER, HeaderValue::from_static("7"));
        assert_eq!(retry_after(&h), Some(Duration::from_secs(7)));
        let later = std::time::SystemTime::now() + Duration::from_secs(90);
        h.insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&httpdate::fmt_http_date(later)).unwrap(),
        );
        let d = retry_after(&h).unwrap();
        assert!(
            d > Duration::from_secs(80) && d <= Duration::from_secs(90),
            "{d:?}"
        );
        h.insert(header::RETRY_AFTER, HeaderValue::from_static("soon"));
        assert_eq!(retry_after(&h), None);
    }

    /// #2730, decided 2026-12-11: a busy server is asked again after 1, 2, 4, 8 and 15 s, then
    /// every 15 to 30 s; never given up on while one of our connections to it is open (sooner
    /// when one ends); given up on after `busy_give_up` with none of ours open. A Retry-After is
    /// waited out, at most a minute, at least `retry_delay`.
    #[test]
    fn a_busy_server_is_waited_for_while_ours_are_open() {
        let s = Duration::from_secs;
        let opts = Options {
            busy_give_up: Duration::from_millis(200),
            ..Options::default()
        };
        let steps: Vec<_> = (1..=5).map(|t| busy_step(s(1), t)).collect();
        assert_eq!(steps, [s(1), s(2), s(4), s(8), s(15)]);
        for t in 6..40 {
            let w = busy_step(s(1), t);
            assert!(s(15) <= w && w <= s(30), "try {t}: {w:?}");
        }
        // One of ours open to it: waits wake when it ends, and never give up.
        let server = "busy-unit-test.invalid:1";
        let ours = crate::hosts::OwnConnection::open(server);
        let mut busy = Busy::default();
        for t in 1..=8 {
            let w = busy
                .next(&opts, server, None)
                .expect("never given up while ours are open");
            assert!(w.wakes);
            if t == 1 {
                assert_eq!(w.most, s(1));
            }
            // sleep-ok: the point: more than `busy_give_up` passes while ours are open.
            std::thread::sleep(Duration::from_millis(40));
        }
        // Its Retry-After counts, within a minute and no less than a retry's delay.
        let w = busy.next(&opts, server, Some(s(7))).unwrap();
        assert_eq!((w.most, w.wakes), (s(7), false));
        assert_eq!(busy.next(&opts, server, Some(s(600))).unwrap().most, s(60));
        assert_eq!(busy.next(&opts, server, Some(s(0))).unwrap().most, s(1));
        // None of ours open: tried until `busy_give_up` has passed since then.
        drop(ours);
        assert_eq!(crate::hosts::own_open(server), 0);
        let w = busy
            .next(&opts, server, None)
            .expect("not given up at once");
        assert!(!w.wakes);
        // sleep-ok: the point: `busy_give_up` passes with none of ours open.
        std::thread::sleep(Duration::from_millis(250));
        assert!(busy.next(&opts, server, None).is_none(), "given up");
        // The server answered: a new busy spell starts from the first wait.
        busy.reset();
        assert_eq!(busy.next(&opts, server, None).unwrap().most, s(1));
    }

    #[test]
    fn dead_links_are_not_retried() {
        for s in [401, 403, 404, 410, 416] {
            assert!(
                Error::Status(StatusCode::from_u16(s).unwrap()).link_dead(),
                "{s}"
            );
        }
        for s in [500, 502] {
            assert!(
                !Error::Status(StatusCode::from_u16(s).unwrap()).link_dead(),
                "{s}"
            );
        }
        assert!(!Error::Throttled(StatusCode::SERVICE_UNAVAILABLE, None).link_dead());
    }

    /// #1682: a part file a program holds open and won't let be renamed (a video player Preview
    /// opened it in) still finishes: the file is there under its own name.
    #[cfg(windows)]
    #[test]
    fn a_part_a_player_holds_open_still_finishes() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("v.mkv.mdm.part");
        let to = dir.path().join("v.mkv");
        std::fs::write(&part, b"video").unwrap();
        // A player's open: reading, sharing reading and writing but not deleting (the C
        // runtime's, as VLC opens files).
        let player = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&part)
            .unwrap();
        assert!(
            std::fs::rename(&part, &to).is_err(),
            "the player stops a rename"
        );
        assert_eq!(finish_part(&part, &to).unwrap(), Finished::Renamed);
        assert_eq!(std::fs::read(&to).unwrap(), b"video");
        drop(player);
    }

    /// #2638: Android refuses (EPERM) to rename a part file that isn't MDM's any more (its
    /// shared storage, after a reinstall). The finished download is copied to a new file of
    /// MDM's own under its name, its date kept, and the part file goes.
    #[test]
    fn a_part_the_system_wont_let_be_renamed_is_copied_to_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("song.mp3.mdm.part");
        let to = dir.path().join("song.mp3");
        std::fs::write(&part, b"every byte").unwrap();
        let day = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::options()
            .write(true)
            .open(&part)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(day))
            .unwrap();
        let eperm = |e: &io::Error| e.raw_os_error() == Some(1);
        let refuse = |_: &Path, _: &Path| Err(io::Error::from_raw_os_error(1));
        let done = finish_part_with(&part, &to, eperm, refuse).unwrap();
        assert_eq!(done, Finished::Copied(to.clone(), false));
        assert_eq!(std::fs::read(&to).unwrap(), b"every byte");
        assert_eq!(std::fs::metadata(&to).unwrap().modified().unwrap(), day);
        assert!(!part.exists(), "the part file went");

        // Its name taken meanwhile (a file the system may hide from MDM): a free variant,
        // never over the other file.
        std::fs::write(&part, b"second").unwrap();
        let done = finish_part_with(&part, &to, eperm, refuse).unwrap();
        let other = dir.path().join("song (1).mp3");
        assert_eq!(done, Finished::Copied(other.clone(), false));
        assert_eq!(std::fs::read(&to).unwrap(), b"every byte");
        assert_eq!(std::fs::read(&other).unwrap(), b"second");

        // Another refusal is the error it was, and nothing is copied.
        std::fs::write(&part, b"third").unwrap();
        let busy = |_: &Path, _: &Path| Err(io::Error::from_raw_os_error(13));
        let to3 = dir.path().join("three.mp3");
        let e = finish_part_with(&part, &to3, eperm, busy).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(13));
        assert!(!to3.exists() && part.exists());

        // Off Android, a refused rename isn't taken for the owner's.
        #[cfg(not(target_os = "android"))]
        assert!(!owner_refused(&io::Error::from_raw_os_error(1)));
    }

    #[test]
    fn a_server_that_is_down_is_waited_out() {
        let o = Options::default();
        let many = o.max_retries + 3;
        let now = std::time::Instant::now();
        let down = Error::Status(StatusCode::from_u16(523).unwrap());
        assert!(down.transient());
        assert!(keep_trying(&o, many, &down, Some(now)));
        // A busy server has its own wait (`Busy`), not this one.
        assert!(!Error::Throttled(StatusCode::SERVICE_UNAVAILABLE, None).server_down());
        if let Some(long_ago) = now.checked_sub(DOWN_PATIENCE) {
            assert!(!keep_trying(&o, many, &down, Some(long_ago)));
        }
        // Not down: the usual few tries.
        let other = Error::Status(StatusCode::from_u16(501).unwrap());
        assert!(keep_trying(&o, o.max_retries, &other, Some(now)));
        assert!(!keep_trying(&o, o.max_retries + 1, &other, Some(now)));
    }

    /// #2694: what the app tries again after a download failed, and how long it waits. A
    /// network or server that may come back, yes; a missing file, a refused sign-in or a full
    /// disk, never.
    #[test]
    fn only_passing_failures_are_tried_again_and_the_wait_goes_on_doubling() {
        let net = |kind| Error::Net {
            kind,
            cause: "lab".into(),
        };
        let status = |n| Error::Status(StatusCode::from_u16(n).unwrap());
        for e in [
            net(NetKind::Connect),
            net(NetKind::Timeout),
            net(NetKind::Lost),
            status(502),
            Error::ShortBody,
            Error::Throttled(StatusCode::SERVICE_UNAVAILABLE, None),
        ] {
            assert!(e.transient(), "{e}");
        }
        for e in [
            status(404),
            status(401),
            status(403),
            status(410),
            net(NetKind::Tls),
            Error::DiskFull,
            Error::NoSpace { needed: 2, free: 1 },
            Error::FileChanged,
            Error::Cancelled,
        ] {
            assert!(!e.transient(), "{e}");
        }
        let lost = net(NetKind::Lost);
        assert_eq!(download_retry_wait(&lost, 1), Duration::from_secs(16));
        assert_eq!(download_retry_wait(&lost, 2), Duration::from_secs(30));
        assert_eq!(download_retry_wait(&lost, 9), Duration::from_secs(30));
        let after = Error::Throttled(StatusCode::TOO_MANY_REQUESTS, Some(Duration::from_secs(5)));
        assert_eq!(download_retry_wait(&after, 1), Duration::from_secs(5));
    }

    #[test]
    fn credentials_stay_with_their_host() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("sid=1"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic x"));
        h.insert(header::REFERER, HeaderValue::from_static("https://site/"));
        let u = |s: &str| Url::parse(s).unwrap();
        let same = scoped_headers(&h, &u("https://site/a"), &u("https://site/b"));
        assert!(same.contains_key(header::COOKIE) && same.contains_key(header::AUTHORIZATION));
        let cdn = scoped_headers(&h, &u("https://site/a"), &u("https://cdn.example/a"));
        assert!(!cdn.contains_key(header::COOKIE) && !cdn.contains_key(header::AUTHORIZATION));
        assert!(
            cdn.contains_key(header::REFERER),
            "non-credential headers stay"
        );
        let down = scoped_headers(&h, &u("https://site/a"), &u("http://site/a"));
        assert!(
            !down.contains_key(header::COOKIE),
            "no credentials over a https -> http downgrade"
        );
        let port = scoped_headers(&h, &u("http://site/a"), &u("http://site:8080/a"));
        assert!(
            !port.contains_key(header::COOKIE),
            "another port is another origin"
        );
    }

    /// To where the browser's download ended, the Referer goes as the browser sent it there.
    #[test]
    fn the_referer_goes_where_the_browser_ended_as_browsers_send_it() {
        let page = "https://site.test/f/7?step=2";
        let link: Url = "https://site.test/d/7".parse().unwrap();
        let sent = |referer: &'static str, end: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::REFERER, HeaderValue::from_static(referer));
            let h = headers_at_end(&h, &link, &end.parse().unwrap());
            h.get(header::REFERER)
                .map(|v| v.to_str().unwrap().to_owned())
        };
        assert_eq!(sent(page, "https://site.test/a.zip").as_deref(), Some(page));
        for end in ["https://files.test/a.zip", "https://site.test:8443/a.zip"] {
            assert_eq!(
                sent(page, end).as_deref(),
                Some("https://site.test/"),
                "{end}"
            );
        }
        assert_eq!(sent(page, "http://files.test/a.zip"), None);
        assert_eq!(
            sent("file:///home/a.html", "https://files.test/a.zip"),
            None
        );
        assert_eq!(
            sent("http://site.test:81/f", "http://files.test/a.zip").as_deref(),
            Some("http://site.test:81/")
        );
    }

    #[test]
    fn a_drive_links_cookies_go_to_drives_own_hosts_only() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("SID=1"));
        let u = |s: &str| Url::parse(s).unwrap();
        let link = u("https://drive.google.com/file/d/x/view");
        for to in [
            "https://drive.usercontent.google.com/download?id=x",
            "https://docs.google.com/document/d/x/export",
        ] {
            assert!(
                scoped_headers(&h, &link, &u(to)).contains_key(header::COOKIE),
                "{to}"
            );
        }
        for to in [
            "https://accounts.google.com/ServiceLogin",
            "https://doc-0.docs.googleusercontent.com/export/x",
            "http://drive.usercontent.google.com/download?id=x",
        ] {
            assert!(
                !scoped_headers(&h, &link, &u(to)).contains_key(header::COOKIE),
                "{to}"
            );
        }
    }

    #[test]
    fn an_archive_org_links_cookies_go_to_archive_storage_nodes() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("logged-in-user=user; logged-in-sig=sig"),
        );
        let u = |s: &str| Url::parse(s).unwrap();
        let link = u("https://archive.org/download/sample-item/sample.pdf");
        for to in [
            "https://ia600100.us.archive.org/24/items/sample-item/sample.pdf",
            "https://ia800102.us.archive.org/items/sample-item/sample.pdf",
            "https://dn720303.ca.archive.org/0/items/sample-item/sample.pdf",
        ] {
            assert!(
                scoped_headers(&h, &link, &u(to)).contains_key(header::COOKIE),
                "{to}"
            );
        }
        for to in [
            "https://attacker.example/sample.pdf",
            "https://notarchive.org/download",
            "http://ia600100.us.archive.org/sample.pdf",
        ] {
            assert!(
                !scoped_headers(&h, &link, &u(to)).contains_key(header::COOKIE),
                "{to}"
            );
        }
    }

    #[test]
    fn drive_gets_a_browsers_agent_and_only_drive() {
        let u = |s: &str| Url::parse(s).unwrap();
        let browser = Some(sites::gdrive::USER_AGENT);
        // MDM's automatic agent (the default browser's, #668), by default.
        let auto = Options::default();
        assert!(auto.automatic_agent && auto.site_agent());
        for drive in [
            "https://drive.google.com/file/d/x/view",
            "https://drive.usercontent.google.com/download?id=x",
            "http://docs.google.com:8080/document/d/x/export",
        ] {
            assert_eq!(
                request_agent(auto.site_agent(), &u(drive)),
                browser,
                "{drive}"
            );
        }
        for other in [
            "https://example.com/a.zip",
            "https://accounts.google.com/ServiceLogin",
            "https://doc-0.docs.googleusercontent.com/export/x",
            "https://drive.google.com.evil.test/x",
        ] {
            assert_eq!(request_agent(auto.site_agent(), &u(other)), None, "{other}");
        }
        // The browser's own agent (handed over with the download) or the user's wins, even
        // when it is the same text as the automatic one.
        for own in [
            "Mozilla/5.0 Firefox/140.0".to_owned(),
            crate::agent::automatic(),
        ] {
            let mut opts = Options::default();
            opts.speak_as(own);
            assert!(!opts.site_agent());
            assert_eq!(
                request_agent(opts.site_agent(), &u("https://drive.google.com/x")),
                None
            );
        }
        // MDM's former agent, asked with when a browser's is refused (#372), still gets it.
        let mut fallback = Options::default();
        fallback.speak_as(crate::agent::IE11_USER_AGENT.to_owned());
        assert!(fallback.site_agent());
    }

    #[test]
    fn content_range() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_static("bytes 0-99/1000"),
        );
        assert_eq!(parse_content_range(&h).unwrap(), (0, 99, Some(1000)));
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_static("bytes 5-9/*"),
        );
        assert_eq!(parse_content_range(&h).unwrap(), (5, 9, None));
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_static("items 0-1/2"),
        );
        assert!(parse_content_range(&h).is_err());
    }
    /// #1577: the whole file's digests an answer carries (the same whatever its range), and
    /// not what may describe only the part sent (`Content-MD5`) or isn't a digest.
    #[test]
    fn digests_of_reads_the_whole_files_digests() {
        let sha = "6b86e41dfa4757b03e8496a95bf7cb2a3bdf00eda20f1a37b7a2ed3716ffb45a";
        let mut h = HeaderMap::new();
        let mut add = |name: &'static str, v: &str| {
            h.append(name, HeaderValue::from_str(v).unwrap());
        };
        add("x-oss-hash-crc64ecma", "18197294942945379439");
        add("x-cos-hash-crc64ecma", "not-a-number");
        add("x-linked-etag", &sha.to_ascii_uppercase());
        add(
            "x-goog-hash",
            "crc32c=n03x6A==, md5=Ojk9c3dhfxgoKVVHYwFbHQ==",
        );
        add(
            "repr-digest",
            "sha-256=:RK/0qy18MlBSVnWgjwz6lZEWjP/lF5HF9bvEF8FabDg=:",
        );
        add("content-md5", "Ojk9c3dhfxgoKVVHYwFbHQ==");
        add(
            "digest",
            "SHA-256=RK/0qy18MlBSVnWgjwz6lZEWjP/lF5HF9bvEF8FabDg=",
        );
        assert_eq!(
            digests_of(&h),
            [
                "x-oss-hash-crc64ecma=18197294942945379439".to_owned(),
                format!("x-linked-etag={sha}"),
                "x-goog-hash:crc32c=n03x6A==".to_owned(),
                "x-goog-hash:md5=Ojk9c3dhfxgoKVVHYwFbHQ==".to_owned(),
                "repr-digest:sha-256=RK/0qy18MlBSVnWgjwz6lZEWjP/lF5HF9bvEF8FabDg=".to_owned(),
            ]
        );
        let mut h = HeaderMap::new();
        h.insert("x-linked-etag", HeaderValue::from_static("\"abc\""));
        assert!(digests_of(&h).is_empty(), "not a SHA-256");
    }

    fn copy_validators(etag: &str, host: &str, modified: &str) -> Validators {
        Validators::from_response(
            Some(etag),
            Some(modified),
            Some("Wed, 21 Oct 2015 08:00:00 GMT"),
            Some(host),
        )
    }

    #[test]
    fn other_server_copy_accepts_rapidgator_node_rotation() {
        let ours = copy_validators(
            "\"a\"",
            "s1.rapidgator.net",
            "Wed, 21 Oct 2015 07:28:00 GMT",
        );
        let theirs = copy_validators(
            "\"b\"",
            "s2.rapidgator.net",
            "Wed, 21 Oct 2015 07:28:12 GMT",
        );
        let at = Url::parse("https://s2.rapidgator.net/download/token").unwrap();
        assert_ne!(ours.last_modified, theirs.last_modified);
        assert!(is_other_server_copy(&ours, &theirs, &at, true));
        assert!(!is_other_server_copy(&ours, &theirs, &at, false));
        assert!(!is_other_server_copy(&theirs, &theirs, &at, true));
        assert!(!is_other_server_copy(
            &Validators::default(),
            &theirs,
            &at,
            true
        ));
        for etag in [None, Some("W/\"b\""), Some("malformed")] {
            let theirs = Validators::from_response(etag, None, None, at.host_str());
            assert!(!is_other_server_copy(&ours, &theirs, &at, true));
        }
    }

    #[test]
    fn other_server_copy_rejects_generic_mirrors_and_unrelated_hosts() {
        for (old, target) in [
            ("dl1.example.com", "https://dl2.example.com/firmware.bin"),
            (
                "dl1.example.com",
                "https://s2.rapidgator.net/download/token",
            ),
            ("rg.to", "https://s2.rapidgator.net/download/token"),
            (
                "rapidgator.net.example.com",
                "https://s2.rapidgator.net/download/token",
            ),
            (
                "s1.rapidgator.net",
                "https://s2.rapidgator.net.example.com/download/token",
            ),
            (
                "s1.rapidgator.net",
                "https://s2.rapidgator.net/firmware.bin",
            ),
        ] {
            let ours = copy_validators("\"a\"", old, "Wed, 21 Oct 2015 07:28:00 GMT");
            let at = Url::parse(target).unwrap();
            let theirs = copy_validators(
                "\"b\"",
                at.host_str().unwrap(),
                "Wed, 21 Oct 2015 07:28:12 GMT",
            );
            assert!(
                !is_other_server_copy(&ours, &theirs, &at, true),
                "{old} -> {target}"
            );
        }
    }

    #[test]
    fn fresh_validators_match_and_reject() {
        let host = "dl.example.com";
        let at = Url::parse("https://dl.example.com/file.zip").unwrap();
        let lm = "Wed, 21 Oct 2015 07:28:00 GMT";
        let lm2 = "Wed, 21 Oct 2015 08:00:00 GMT";
        let ours = copy_validators("\"v1\"", host, lm);

        // Matching ETag passes.
        let same = copy_validators("\"v1\"", host, lm);
        assert!(validators_match(&ours, &same, &at, true));

        // Different ETag with matching Last-Modified and length passes (per-node ETag).
        let per_node = copy_validators("\"v2\"", host, lm);
        assert!(validators_match(&ours, &per_node, &at, true));
        assert!(!validators_match(&ours, &per_node, &at, false));

        // Different ETag and different Last-Modified fails.
        let changed = copy_validators("\"v2\"", host, lm2);
        assert!(!validators_match(&ours, &changed, &at, true));

        // Another copy of the file, found the same by its bytes earlier (#3486), passes under its
        // ETag, or under its date at the same length; a copy never compared still fails.
        let mut compared = ours.clone();
        compared.same_etags.push("\"v2\"".to_owned());
        assert!(validators_match(&compared, &changed, &at, true));
        let mut compared = ours.clone();
        let lm3 = "Wed, 21 Oct 2015 07:45:00 GMT";
        compared.same_dates.push(lm3.to_owned());
        let copy = copy_validators("\"v2\"", host, lm3);
        assert!(!validators_match(&ours, &copy, &at, true));
        assert!(validators_match(&compared, &copy, &at, true));
        assert!(!validators_match(&compared, &copy, &at, false));
        let third = copy_validators("\"v3\"", host, "Wed, 21 Oct 2015 07:50:00 GMT");
        assert!(!validators_match(&compared, &third, &at, true));
        // The same with dates alone.
        let dated = |d: &str| Validators {
            last_modified: Some(d.to_owned()),
            ..Default::default()
        };
        let mut compared = dated(lm);
        assert!(!validators_match(&compared, &dated(lm2), &at, true));
        compared.same_dates.push(lm2.to_owned());
        assert!(validators_match(&compared, &dated(lm2), &at, true));

        // Server omits validators on probe: allowed (overlap check verifies bytes).
        assert!(validators_match(&ours, &Validators::default(), &at, true));

        // Whole-file digest mismatch rejects even if ETag is absent; match accepts.
        let mut with_digest = ours;
        with_digest.digests = vec!["sha-256=aaaa".to_owned()];
        let wrong_digest = Validators {
            digests: vec!["sha-256=bbbb".to_owned()],
            ..Default::default()
        };
        assert!(!validators_match(&with_digest, &wrong_digest, &at, true));
        let right_digest = Validators {
            digests: vec!["sha-256=aaaa".to_owned()],
            ..Default::default()
        };
        assert!(validators_match(&with_digest, &right_digest, &at, true));
    }
}

#[cfg(test)]
mod end_check_tests {
    use super::*;

    fn h(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(*k, HeaderValue::from_static(v));
        }
        m
    }

    /// #2222: the second look asks from the last byte that arrived; the size it gives says
    /// whether the file came whole.
    #[test]
    fn the_second_look_asks_from_the_last_byte() {
        assert_eq!(end_check_from(1000), 999);
        assert_eq!(end_check_from(0), 0);
    }

    #[test]
    fn a_206_says_whole_or_cut_short_by_its_total() {
        let first = HeaderMap::new();
        let part = StatusCode::PARTIAL_CONTENT;
        let whole = h(&[("content-range", "bytes 999-999/1000")]);
        assert_eq!(end_says(1000, &first, part, &whole), EndSays::Whole);
        let longer = h(&[("content-range", "bytes 999-1999/2000")]);
        assert_eq!(
            end_says(1000, &first, part, &longer),
            EndSays::Short(Some(2000))
        );
        // Its size unsaid, but bytes past the last one that arrived.
        let more = h(&[("content-range", "bytes 999-1500/*")]);
        assert_eq!(end_says(1000, &first, part, &more), EndSays::Short(None));
        // Only the last byte, size unsaid: nothing tells.
        let last = h(&[("content-range", "bytes 999-999/*")]);
        assert_eq!(end_says(1000, &first, part, &last), EndSays::Unknown);
        // Shorter than what arrived: not this file.
        let shorter = h(&[("content-range", "bytes 0-499/500")]);
        assert_eq!(end_says(1000, &first, part, &shorter), EndSays::Unknown);
        assert_eq!(
            end_says(1000, &first, part, &HeaderMap::new()),
            EndSays::Unknown
        );
    }

    #[test]
    fn a_200_says_by_its_length_and_nothing_without_one() {
        let first = HeaderMap::new();
        let ok = StatusCode::OK;
        assert_eq!(
            end_says(1000, &first, ok, &h(&[("content-length", "1000")])),
            EndSays::Whole
        );
        assert_eq!(
            end_says(1000, &first, ok, &h(&[("content-length", "10")])),
            EndSays::Unknown
        );
        assert_eq!(
            end_says(1000, &first, ok, &HeaderMap::new()),
            EndSays::Unknown
        );
    }

    /// A 200 is the file sent again, the range ignored: a file made as it is asked for (a zip
    /// built on the fly, an export) may come longer the second time. Longer counts as cut short
    /// only when both answers carry the same strong ETag or the same Last-Modified.
    #[test]
    fn a_longer_200_is_cut_short_only_for_the_same_version() {
        let ok = StatusCode::OK;
        // No validators: maybe another copy of a file made on the fly.
        let none = HeaderMap::new();
        let longer = h(&[("content-length", "4000")]);
        assert_eq!(end_says(1000, &none, ok, &longer), EndSays::Unknown);
        // The same strong ETag on both: the same file, longer than what arrived.
        let tagged = h(&[("etag", "\"v1\"")]);
        let longer_tagged = h(&[("etag", "\"v1\""), ("content-length", "4000")]);
        assert_eq!(
            end_says(1000, &tagged, ok, &longer_tagged),
            EndSays::Short(Some(4000))
        );
        // The same weak ETag: equivalent, not the same bytes.
        let weak = h(&[("etag", "W/\"v1\"")]);
        let longer_weak = h(&[("etag", "W/\"v1\""), ("content-length", "4000")]);
        assert_eq!(end_says(1000, &weak, ok, &longer_weak), EndSays::Unknown);
        // The same Last-Modified on both.
        let dated = h(&[("last-modified", "Mon, 01 Jan 2024 00:00:00 GMT")]);
        let longer_dated = h(&[
            ("last-modified", "Mon, 01 Jan 2024 00:00:00 GMT"),
            ("content-length", "4000"),
        ]);
        assert_eq!(
            end_says(1000, &dated, ok, &longer_dated),
            EndSays::Short(Some(4000))
        );
        // A validator only one answer carries proves nothing.
        assert_eq!(end_says(1000, &none, ok, &longer_tagged), EndSays::Unknown);
        assert_eq!(end_says(1000, &tagged, ok, &longer), EndSays::Unknown);
        // Equal lengths stay whole, with or without validators.
        let same = h(&[("content-length", "1000")]);
        assert_eq!(end_says(1000, &none, ok, &same), EndSays::Whole);
    }

    #[test]
    fn refusals_and_other_versions_say_nothing() {
        let first = h(&[
            ("etag", "\"a\""),
            ("last-modified", "Mon, 01 Jan 2024 00:00:00 GMT"),
        ]);
        let part = StatusCode::PARTIAL_CONTENT;
        let other_etag = h(&[("etag", "\"b\""), ("content-range", "bytes 999-1999/2000")]);
        assert_eq!(end_says(1000, &first, part, &other_etag), EndSays::Unknown);
        let other_date = h(&[
            ("last-modified", "Tue, 02 Jan 2024 00:00:00 GMT"),
            ("content-range", "bytes 999-1999/2000"),
        ]);
        assert_eq!(end_says(1000, &first, part, &other_date), EndSays::Unknown);
        // The same version (or none said) counts.
        let same = h(&[("etag", "\"a\""), ("content-range", "bytes 999-1999/2000")]);
        assert_eq!(
            end_says(1000, &first, part, &same),
            EndSays::Short(Some(2000))
        );
        // Another content coding: other bytes.
        let coded = h(&[("content-encoding", "gzip"), ("content-length", "4000")]);
        assert_eq!(
            end_says(1000, &first, StatusCode::OK, &coded),
            EndSays::Unknown
        );
        // A 416 says the file is shorter than what arrived, unless nothing did.
        let unsatisfiable = StatusCode::RANGE_NOT_SATISFIABLE;
        assert_eq!(
            end_says(1000, &first, unsatisfiable, &HeaderMap::new()),
            EndSays::Unknown
        );
        assert_eq!(
            end_says(0, &first, unsatisfiable, &HeaderMap::new()),
            EndSays::Whole
        );
        for refused in [
            StatusCode::FORBIDDEN,
            StatusCode::GONE,
            StatusCode::NOT_FOUND,
        ] {
            assert_eq!(
                end_says(1000, &first, refused, &HeaderMap::new()),
                EndSays::Unknown
            );
        }
    }
}
