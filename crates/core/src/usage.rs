//! The anonymous usage count, as v3 has it: what was done, with a random number
//! for this install. No paths, names or messages, ever.

use crate::api::{COUNT_HOST, agent_within};
use crate::files;
use anyhow::{Error, Result};
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;
use ureq::unversioned::resolver::DefaultResolver;

const TIMEOUT: Duration = Duration::from_secs(10);
/// More is cut off by the service.
const MAX_LABEL: usize = 64;

/// A random UUID for a new install.
pub fn new_install() -> Result<String> {
    let mut id = [0; 16];
    getrandom::fill(&mut id)?;
    id[6] = id[6] & 0x0f | 0x40;
    id[8] = id[8] & 0x3f | 0x80;
    let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}

/// How it went.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// It was begun: the public totals count these.
    Begun,
    Success,
    /// With a coarse class of error: see [`class`].
    Failure(&'static str),
    Cancelled,
}

/// Tells the service what was done. The default one tells nobody.
#[derive(Clone, Default)]
pub struct Counter(Option<Arc<Sender>>);

struct Sender {
    host: String,
    install: String,
    version: String,
}

impl Counter {
    pub fn new(install: &str, version: &str) -> Self {
        Self::at(COUNT_HOST, install, version)
    }

    pub fn is_silent(&self) -> bool {
        self.0.is_none()
    }

    fn at(host: &str, install: &str, version: &str) -> Self {
        // As v3 writes its own.
        let version = format!("V{version}");
        Self(Some(Arc::new(Sender { host: host.into(), install: install.into(), version })))
    }

    /// On a thread of its own. One that doesn't arrive is lost.
    pub fn count(&self, key: &'static str, outcome: Outcome, label: Option<&str>) {
        let Some(sender) = self.0.clone() else { return };
        let label = label.map(str::to_owned);
        let send = move || {
            if let Err(error) = sender.send(key, outcome, label.as_deref()) {
                tracing::debug!("{key} not counted: {error:#}");
            }
        };
        _ = std::thread::Builder::new().name("usage".into()).spawn(send);
    }

    /// Does `work` and counts that it was begun and how it ended.
    pub fn around<T>(&self, key: &'static str, label: Option<&str>, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.count(key, Outcome::Begun, label);
        let result = work();
        let outcome = result.as_ref().map_or_else(|error| Outcome::Failure(class(error)), |_| Outcome::Success);
        self.count(key, outcome, label);
        result
    }
}

impl Sender {
    fn send(&self, key: &str, outcome: Outcome, label: Option<&str>) -> Result<()> {
        let agent = agent_within(TIMEOUT, DefaultResolver::default());
        let body = self.body(key, outcome, label);
        let sent = agent.post(format!("{}/analytics/v2/event", self.host)).send_json(body);
        match sent {
            // A service from before v2 only has totals.
            Err(ureq::Error::StatusCode(404)) if outcome == Outcome::Begun => {
                agent.post(format!("{}/analytics/{key}", self.host)).send_empty()?;
                Ok(())
            }
            sent => Ok(sent.map(drop)?),
        }
    }

    fn body(&self, key: &str, outcome: Outcome, label: Option<&str>) -> Value {
        let status = match outcome {
            Outcome::Begun => "",
            Outcome::Success => "success",
            Outcome::Failure(_) => "failure",
            Outcome::Cancelled => "cancel",
        };
        let mut body = json!({ "id": self.install, "key": key, "status": status, "ver": self.version });
        if let Some(label) = label.filter(|label| !label.is_empty()) {
            body["label"] = label.chars().take(MAX_LABEL).collect::<String>().into();
        }
        if let Outcome::Failure(reason) = outcome {
            body["reason"] = reason.into();
        }
        body
    }
}

/// A class for an error that says nothing about the player.
pub fn class(error: &Error) -> &'static str {
    if let Some(error) = error.chain().find_map(|cause| cause.downcast_ref::<ureq::Error>()) {
        match error {
            ureq::Error::Timeout(_) => return "timeout",
            ureq::Error::StatusCode(404) => return "not_found",
            ureq::Error::Io(error) if error.kind() == ErrorKind::TimedOut => return "timeout",
            _ => return "network",
        }
    }
    match files::system_error(error) {
        Some(ErrorKind::PermissionDenied) => "permission",
        Some(ErrorKind::NotFound) => "not_found",
        Some(ErrorKind::TimedOut) => "timeout",
        Some(_) => "io",
        None => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    /// Answers with these codes, one after the other, and gives the requests.
    fn service(answers: &'static [u16]) -> (String, Receiver<(String, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (host, (send, requests)) = (format!("http://{}", listener.local_addr().unwrap()), channel());
        std::thread::spawn(move || {
            for status in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut first, mut length) = (String::new(), 0);
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(given) = line.to_lowercase().strip_prefix("content-length:") {
                        length = given.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                let path = first.split(' ').nth(1).unwrap().to_string();
                send.send((path, serde_json::from_slice(&body).unwrap_or_default())).unwrap();
            }
        });
        (host, requests)
    }

    #[test]
    fn says_what_was_done_and_nothing_else() {
        let (host, requests) = service(&[200, 200]);
        let counter = Counter::at(&host, "id", "4.0.0");
        let denied =
            || Err::<(), _>(Error::from(std::io::Error::from(ErrorKind::PermissionDenied)).context("/home/me"));
        counter.around("install_localization", Some(&"n".repeat(80)), denied).unwrap_err();
        let mut bodies: Vec<_> = requests.iter().take(2).map(|(_, body)| body).collect();
        bodies.sort_by_key(|body| body["status"].as_str().unwrap().len());
        let label = "n".repeat(64);
        let begun = json!({ "id": "id", "key": "install_localization", "status": "", "label": label, "ver": "V4.0.0" });
        let mut failed = begun.clone();
        failed["status"] = "failure".into();
        failed["reason"] = "permission".into();
        assert_eq!(bodies, [begun, failed]);
    }

    #[test]
    fn an_old_service_gets_the_total() {
        let (host, requests) = service(&[404, 200]);
        Counter::at(&host, "id", "4.0.0").count("launch", Outcome::Begun, None);
        let paths: Vec<_> = requests.iter().take(2).map(|(path, _)| path).collect();
        assert_eq!(paths, ["/analytics/v2/event", "/analytics/launch"]);
    }

    #[test]
    fn classes_say_nothing_of_the_player() {
        assert_eq!(class(&anyhow!("/home/me/secret")), "unknown");
        assert_eq!(class(&Error::from(ureq::Error::StatusCode(502)).context("x")), "network");
        assert_eq!(class(&std::io::Error::from(ErrorKind::NotFound).into()), "not_found");
    }

    #[test]
    fn ids_are_uuids_and_differ() {
        let (one, two) = (new_install().unwrap(), new_install().unwrap());
        assert_ne!(one, two);
        let parts: Vec<_> = one.split('-').map(str::len).collect();
        assert_eq!((parts, &one[14..15]), (vec![8, 4, 4, 4, 12], "4"));
        assert!("89ab".contains(&one[19..20]));
    }
}
