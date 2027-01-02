//! What a magnet link's lookup writes in MDM's log while it waits for the torrent's details
//! (#1769): what the DHT, the trackers and the peers gave, and why peers were given up on. A
//! link that never gets its details can then be explained from the log alone.
//!
//! Counts only. People paste their log in public, so a line never holds the torrent's name or
//! hash, an address, a tracker (its address may carry a passkey) or an engine error's text (it
//! may name any of them). Lookups are told apart by a number.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use librqbit::PeerFailure;
use tokio::time::Instant;

use crate::{Lookup, LookupStatus, Tries};

/// How often a lookup that waits says how it goes.
pub(crate) const EVERY: Duration = Duration::from_secs(30);

/// How a lookup ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Found,
    TimedOut,
    Failed,
}

/// One lookup's lines. Dropped before [`LookupLog::end`], it was cancelled (the window was
/// closed, or another link entered), and says so.
pub(crate) struct LookupLog<'a> {
    lookup: &'a Lookup,
    number: usize,
    started: Instant,
    ended: bool,
}

impl<'a> LookupLog<'a> {
    pub(crate) fn start(lookup: &'a Lookup) -> LookupLog<'a> {
        static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
        LookupLog {
            lookup,
            number: LOOKUPS.fetch_add(1, Ordering::Relaxed) + 1,
            started: Instant::now(),
            ended: false,
        }
    }

    /// Waits for `lookup`, with a line `every` so often.
    pub(crate) async fn watch<F: Future>(&self, lookup: F, every: Duration) -> F::Output {
        let mut lookup = std::pin::pin!(lookup);
        let mut tick = tokio::time::interval_at(self.started + every, every);
        // After a sleep of the computer: one line, not one for each that was missed.
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                done = &mut lookup => return done,
                _ = tick.tick() => self.write("still waiting for the torrent's details"),
            }
        }
    }

    pub(crate) fn end(mut self, how: End) {
        self.ended = true;
        self.write(match how {
            End::Found => "got the torrent's details",
            End::TimedOut => "no details in the time given, stopped waiting",
            End::Failed => "ended with an error, no details",
        });
    }

    fn write(&self, what: &str) {
        tracing::info!(
            "torrents: magnet link {}, {} s: {what}. {}",
            self.number,
            self.started.elapsed().as_secs(),
            counts(&self.lookup.status())
        );
    }
}

impl Drop for LookupLog<'_> {
    fn drop(&mut self) {
        if !self.ended {
            self.write("cancelled before the details came");
        }
    }
}

/// A lookup's figures in one line. English, as the whole log is.
fn counts(s: &LookupStatus) -> String {
    let mut out = String::new();
    // Writing to a String can't fail.
    let _ = if s.dht {
        write!(
            out,
            "DHT: {} nodes known, {} addresses given; ",
            s.dht_nodes, s.from_dht
        )
    } else {
        write!(out, "DHT: off; ")
    };
    let _ = write!(
        out,
        "trackers: {} asked, {} answered, {} failed, {} addresses given; \
         local network: {} addresses given; ",
        s.trackers, s.trackers_answered, s.trackers_failed, s.from_trackers, s.from_lsd
    );
    let _ = write!(out, "peers: {} found, {} tried", s.peers, s.tried);
    let mut over = |name: &str, t: Tries| {
        let _ = write!(out, ", {name} {} tried {} connected", t.tried, t.connected);
    };
    // Through a proxy, that is the only way out.
    if s.proxy.tried > 0 {
        over("through the proxy", s.proxy);
    } else {
        over("TCP", s.tcp);
        over("uTP", s.utp);
    }
    let _ = write!(
        out,
        ", {} answered as BitTorrent peers, {} given up on",
        s.connected, s.failed
    );
    let mut sep = " (";
    for why in PeerFailure::ALL {
        let n = s.failures[why as usize];
        if n > 0 {
            let _ = write!(out, "{sep}{n} {}", reason(why));
            sep = ", ";
        }
    }
    if sep == ", " {
        out.push(')');
    }
    if s.asked_again > 0 {
        let _ = write!(
            out,
            ", {} asked again after the network changed",
            s.asked_again
        );
    }
    out
}

fn reason(why: PeerFailure) -> &'static str {
    match why {
        PeerFailure::Refused => "refused the connection",
        PeerFailure::NoAnswer => "never answered",
        PeerFailure::Unreachable => "unreachable from this computer",
        PeerFailure::Blocked => "blocked on this computer (a firewall)",
        PeerFailure::Proxy => "not connected by the proxy",
        PeerFailure::Encryption => "without the encryption required",
        PeerFailure::HungUp => "closed the connection before the handshake",
        PeerFailure::Silent => "connected but silent",
        PeerFailure::WrongTorrent => "for another torrent",
        PeerFailure::NoMetadata => "without the details to give",
        PeerFailure::Closed => "closed the connection before the details were whole",
        PeerFailure::Other => "for another reason",
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use librqbit::{
        AddTorrent, AddTorrentOptions, ListenerMode, ListenerOptions, Session, SessionOptions,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::{Config, Source, Torrents};

    const NAME: &str = "Private Holiday Film";
    const PASSKEY: &str = "f00dpasskeyf00d";

    /// What reaches `mdm.log`, with the app's own filter (`mdm_crash::logs`), while it lives.
    /// It is this thread's: the tests run on one, their sessions included.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Log {
        fn start() -> (Log, tracing::subscriber::DefaultGuard) {
            let log = Log::default();
            let to = log.clone();
            let guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_env_filter(tracing_subscriber::EnvFilter::new("warn,mdm_torrent=info"))
                    .with_ansi(false)
                    .with_writer(move || to.clone())
                    .finish(),
            );
            (log, guard)
        }

        /// The lookups' lines since the last call, none of which may hold what `private` lists.
        fn take(&self, private: &[&str]) -> Vec<String> {
            let text = String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap();
            let lines: Vec<String> = text
                .lines()
                .filter(|l| l.contains("magnet link "))
                .map(str::to_owned)
                .collect();
            let low = lines.join("\n").to_lowercase();
            for p in private {
                assert!(!low.contains(&p.to_lowercase()), "{p} is in the log: {low}");
            }
            // Whatever the address: none of an IPv4 or IPv6 one's shapes, and no link.
            for word in low.split([' ', ',', ';', '(', ')']).skip(1) {
                let word = word.trim_end_matches(['.', ':']);
                assert!(
                    word.parse::<std::net::IpAddr>().is_err()
                        && word.parse::<SocketAddr>().is_err()
                        && !word.contains("://"),
                    "{word} is in the log: {low}"
                );
            }
            lines
        }
    }

    /// A session on loopback, without the DHT, local discovery or another peer source.
    async fn session(state: &Path) -> Torrents {
        Torrents::start(Config {
            dht: false,
            offline: true,
            require_authorization: false,
            ..Config::new(state.to_owned())
        })
        .await
        .unwrap()
    }

    /// The same, but it asks trackers, which an offline session never does.
    async fn session_with_trackers(state: &Path) -> Torrents {
        Torrents::start(Config {
            dht: false,
            lsd: false,
            upnp: false,
            listen_ip: Some(Ipv4Addr::LOCALHOST.into()),
            require_authorization: false,
            ..Config::new(state.to_owned())
        })
        .await
        .unwrap()
    }

    /// A peer or tracker on loopback that treats each connection as `f` says.
    async fn server<F, Fut>(f: F) -> SocketAddr
    where
        F: Fn(TcpStream) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let at = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                tokio::spawn(f(s));
            }
        });
        at
    }

    /// A tracker that answers with no peers.
    async fn empty_tracker() -> SocketAddr {
        server(|mut s| async move {
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf).await {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => return,
                }
            }
            let body = "d8:intervali1800e5:peers0:e";
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            let _ = s.write_all((head + body).as_bytes()).await;
        })
        .await
    }

    /// Takes connections and never says a word.
    async fn silent_peer() -> SocketAddr {
        server(|s| async move {
            let _open = s;
            std::future::pending::<()>().await
        })
        .await
    }

    /// A port nobody listens on, and which the system never hands out to a program. Not a port
    /// bound without listening: a Mac answers nothing there, where the others refuse.
    const CLOSED: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 1);

    /// #1769: no peers found, peers that refuse and peers that never answer each read
    /// differently in the log, while the lookup waits and at its end, and no line names the
    /// torrent, a tracker or a peer.
    #[tokio::test]
    async fn the_log_says_why_a_magnet_waits_and_names_nobody() {
        let (log, _guard) = Log::start();
        let tmp = tempfile::tempdir().unwrap();
        let t = session_with_trackers(&tmp.path().join("s")).await;
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let good = empty_tracker().await;
        let bad = server(|s| async move { drop(s) }).await;
        let refusing = CLOSED;
        let silent = silent_peer().await;
        // Given straight to the engine, as MDM leaves trackers on this computer out; its one
        // tracker that answers keeps each lookup waiting once its peers have all failed.
        let magnet = format!(
            "magnet:?xt=urn:btih:{hash}&dn={}&tr=http://{good}/{PASSKEY}/announce\
             &tr=http://{bad}/{PASSKEY}/announce",
            NAME.replace(' ', "+")
        );
        let addresses = [good, bad, refusing, silent].map(|a| a.to_string());
        let mut private = vec![hash, NAME, "Holiday", PASSKEY, "127.0.0.1"];
        private.extend(addresses.iter().map(String::as_str));

        let cases: [(Vec<SocketAddr>, &str); 3] = [
            (
                Vec::new(),
                "peers: 0 found, 0 tried, TCP 0 tried 0 connected, uTP 0 tried 0 connected, \
                 0 answered as BitTorrent peers, 0 given up on",
            ),
            (
                vec![refusing],
                "peers: 1 found, 1 tried, TCP 1 tried 0 connected, uTP 1 tried 0 connected, \
                 0 answered as BitTorrent peers, 1 given up on (1 refused the connection)",
            ),
            (
                vec![silent],
                "peers: 1 found, 1 tried, TCP 1 tried 1 connected, uTP 0 tried 0 connected, \
                 0 answered as BitTorrent peers, 1 given up on (1 connected but silent)",
            ),
        ];
        for (peers, want) in cases {
            let lookup = Lookup::default();
            lookup.trackers.store(2, Ordering::Relaxed);
            let opts = AddTorrentOptions {
                list_only: true,
                metadata_progress: Some(lookup.engine.clone()),
                initial_peers: (!peers.is_empty()).then_some(peers.clone()),
                // Shorter than the app's 10 s, for the test to be quick; longer than the 2 s
                // Windows takes to say that a port is closed.
                peer_opts: Some(librqbit::PeerConnectionOptions {
                    connect_timeout: Some(Duration::from_secs(5)),
                    read_write_timeout: Some(Duration::from_secs(2)),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let asked = t.ask_swarm(
                AddTorrent::from_url(magnet.clone()),
                opts,
                Duration::from_secs(300),
                Some(LookupLog::start(&lookup)),
                Duration::from_millis(200),
            );
            // Until every peer is given up on and both trackers were heard from: the last line.
            let settled = async {
                loop {
                    let s = lookup.status();
                    if s.failed == peers.len() && s.trackers_answered + s.trackers_failed == 2 {
                        return;
                    }
                    // sleep-ok: a poll interval.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                r = asked => panic!(
                    "nobody has this torrent, yet its lookup ended: {:?}",
                    r.map(|a| a.map(|_| "found"))
                ),
                r = tokio::time::timeout(Duration::from_secs(60), settled) => {
                    r.unwrap_or_else(|_| panic!("{:?}", lookup.status()))
                }
            }
            let lines = log.take(&private);
            let last = lines.last().unwrap();
            assert!(last.contains("cancelled before the details came"), "{last}");
            assert!(last.contains("DHT: off; "), "{last}");
            assert!(
                last.contains("trackers: 2 asked, 1 answered, 1 failed, 0 addresses given"),
                "{last}"
            );
            assert!(last.ends_with(want), "{last}\nwanted {want}");
        }

        // The lines while it waits, and the one when the time is over.
        let lookup = Lookup::default();
        let asked = t
            .ask_swarm(
                AddTorrent::from_url(magnet),
                AddTorrentOptions {
                    list_only: true,
                    metadata_progress: Some(lookup.engine.clone()),
                    ..Default::default()
                },
                Duration::from_millis(1500),
                Some(LookupLog::start(&lookup)),
                Duration::from_millis(500),
            )
            .await;
        assert!(asked.is_none());
        let lines = log.take(&private);
        let (last, waiting) = lines.split_last().unwrap();
        assert!(last.contains("no details in the time given"), "{last}");
        assert!(!waiting.is_empty(), "{lines:?}");
        for l in waiting {
            assert!(l.contains("still waiting"), "{lines:?}");
        }
        t.stop().await;
    }

    /// #1769: the details got, from a peer that takes only uTP, through MDM's own call and
    /// though its caller doesn't watch the lookup.
    #[tokio::test]
    async fn the_log_says_when_a_magnets_details_come() {
        let (log, _guard) = Log::start();
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join(NAME);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 100_000]).unwrap();
        let made = librqbit::create_torrent(
            &src,
            librqbit::CreateTorrentOptions {
                name: Some(NAME),
                ..Default::default()
            },
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let seeder = Session::new_with_opts(
            tmp.path().join("seed"),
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
                AddTorrent::from_bytes(made.as_bytes().unwrap()),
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
        tokio::time::timeout(Duration::from_secs(30), seeding.wait_until_completed())
            .await
            .expect("the seeder has it all")
            .unwrap();
        let at = seeder.listen_addr().unwrap();
        let hash = made.info_hash().as_string();
        let t = session(&tmp.path().join("s")).await;
        let link = format!("magnet:?xt=urn:btih:{hash}&dn=Private+Holiday+Film&x.pe={at}");
        let meta = t
            .metadata(
                &Source::magnet(&link).unwrap(),
                Duration::from_secs(60),
                None,
            )
            .await
            .unwrap();
        assert_eq!(meta.name, NAME);
        let lines = log.take(&[&hash, NAME, "Holiday", "127.0.0.1", &at.to_string()]);
        let last = lines.last().unwrap();
        assert!(last.contains("got the torrent's details"), "{last}");
        assert!(
            last.ends_with(
                "peers: 1 found, 1 tried, TCP 1 tried 0 connected, uTP 1 tried 1 connected, \
                 1 answered as BitTorrent peers, 0 given up on"
            ),
            "{last}"
        );
        // A .torrent file is read, not looked up: no line.
        t.metadata(&Source::File(meta.torrent), Duration::from_secs(10), None)
            .await
            .unwrap();
        assert_eq!(log.take(&[]), Vec::<String>::new());
        t.stop().await;
        seeder.stop().await;
    }

    /// Every reason has its words, a peer given up on is in one of them, and a proxy's peers
    /// are said to go through it.
    #[test]
    fn every_reason_is_counted_in_the_line() {
        let mut s = LookupStatus {
            dht: true,
            dht_nodes: 120,
            from_dht: 90,
            peers: 80,
            tried: 78,
            asked_again: 5,
            proxy: Tries {
                tried: 78,
                connected: 9,
            },
            ..Default::default()
        };
        for (n, why) in PeerFailure::ALL.into_iter().enumerate() {
            s.failures[why as usize] = n + 1;
        }
        s.failed = s.failures.iter().sum();
        assert_eq!(s.failed, 78);
        assert_eq!(
            counts(&s),
            "DHT: 120 nodes known, 90 addresses given; trackers: 0 asked, 0 answered, 0 failed, \
             0 addresses given; local network: 0 addresses given; peers: 80 found, 78 tried, \
             through the proxy 78 tried 9 connected, 0 answered as BitTorrent peers, \
             78 given up on (1 refused the connection, 2 never answered, \
             3 unreachable from this computer, 4 blocked on this computer (a firewall), \
             5 not connected by the proxy, 6 without the encryption required, \
             7 closed the connection before the handshake, 8 connected but silent, \
             9 for another torrent, 10 without the details to give, \
             11 closed the connection before the details were whole, 12 for another reason), \
             5 asked again after the network changed"
        );
    }
}
