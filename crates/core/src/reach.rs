//! The address at which a site answers fastest, where the one the system is
//! told is slow or wrong.

use crate::api::{PinnedResolver, agent_within, lookup};
use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use ureq::unversioned::resolver::DefaultResolver;

/// DNS over HTTPS, by address, so that nobody on the way changes the answers.
const SERVERS: [&str; 3] = ["https://223.6.6.6/resolve", "https://1.1.1.1/dns-query", "https://8.8.8.8/resolve"];
/// Some of them are out of reach in some countries.
const DNS_TIME: Duration = Duration::from_secs(4);
const SITE_TIME: Duration = Duration::from_secs(8);
/// More of one name is no use.
const MOST: usize = 16;

/// Asks for every address the servers know and returns the fastest, with the
/// time its answer took. `None` if nobody knows one that answers.
pub fn fastest(host: &str) -> Option<(IpAddr, Duration)> {
    fastest_of(&format!("https://{host}/"), 443, &addresses(host))
}

fn addresses(host: &str) -> BTreeSet<IpAddr> {
    let ask = |server: &str| {
        lookup(&agent_within(DNS_TIME, DefaultResolver::default()), server, host, "A").unwrap_or_default()
    };
    let answers = in_parallel(SERVERS, ask);
    // A CNAME's record is a name.
    answers.iter().flatten().filter_map(|record| record.parse().ok()).collect()
}

fn fastest_of(url: &str, port: u16, addresses: &BTreeSet<IpAddr>) -> Option<(IpAddr, Duration)> {
    let times = in_parallel(addresses.iter().take(MOST), |ip| {
        let agent = agent_within(SITE_TIME, PinnedResolver(SocketAddr::new(*ip, port)));
        let start = Instant::now();
        // The certificate has to be the site's; what it answers doesn't matter.
        let answer = agent.head(url).config().max_redirects(0).http_status_as_error(false).build().call();
        answer.ok().map(|_| (*ip, start.elapsed()))
    });
    times.into_iter().flatten().min_by_key(|(_, time)| *time)
}

fn in_parallel<T: Send, R: Send>(items: impl IntoIterator<Item = T>, work: impl Fn(T) -> R + Sync) -> Vec<R> {
    let work = &work;
    std::thread::scope(|scope| {
        let threads: Vec<_> = items.into_iter().map(|item| scope.spawn(move || work(item))).collect();
        threads.into_iter().filter_map(|thread| thread.join().ok()).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn the_first_to_answer_wins_and_the_name_stays() {
        let slow = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = slow.local_addr().unwrap().port();
        let fast = TcpListener::bind(("127.0.0.2", port)).unwrap();
        let serve = |listener: TcpListener, wait: u64| {
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut head = [0; 512];
                let length = stream.read(&mut head).unwrap();
                std::thread::sleep(Duration::from_millis(wait));
                let _ = stream.write_all(b"HTTP/1.1 301 Moved\r\nlocation: /x\r\ncontent-length: 0\r\n\r\n");
                String::from_utf8_lossy(&head[..length]).to_lowercase()
            })
        };
        let (_slow, fast) = (serve(slow, 1000), serve(fast, 0));
        // Nothing listens at the third.
        let addresses = ["127.0.0.1", "127.0.0.2", "127.0.0.3"].map(|ip| ip.parse().unwrap()).into();
        let found = fastest_of(&format!("http://site.example:{port}/"), port, &addresses);
        assert_eq!(found.unwrap().0.to_string(), "127.0.0.2");
        assert!(fast.join().unwrap().contains("host: site.example"));
        assert_eq!(fastest_of("http://site.example/", 1, &BTreeSet::new()), None);
    }

    #[test]
    #[ignore = "asks the network"]
    fn the_real_sites() {
        for host in ["robertsspaceindustries.com", "support.robertsspaceindustries.com", "www.recaptcha.net"] {
            println!("{host} {:?} {:?}", addresses(host), fastest(host));
        }
    }
}
