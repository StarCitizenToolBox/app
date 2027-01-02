//! `net.fetch`: HTTPS to declared hosts.

use crate::module::{Caller, Capability, ErrorKind, HostError, Module, Op, Risk, Text};
use crate::modules::{only_keys, strings, text};
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD as BASE64;
use serde_json::{Map, Value as Json, json};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;
use url::{Host, Url};

pub struct Request {
    pub url: Url,
    pub post: bool,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// The most bytes to read of the answer.
    pub limit: u64,
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// One request and its answer, redirects included as answers: whoever asked
/// decides whether to follow.
pub trait Http: Send + Sync {
    fn send(&self, request: &Request) -> Result<Response, HostError>;

    /// The same with the body still to come, for large files: without a limit,
    /// and without one for the time it takes as a whole.
    fn open(&self, request: &Request) -> Result<Opened, HostError> {
        let Response { status, headers, body } = self.send(request)?;
        Ok(Opened { status, headers, body: Box::new(std::io::Cursor::new(body)) })
    }
}

pub struct Opened {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}

/// The real network.
pub struct Web {
    agent: ureq::Agent,
    /// For large files.
    patient: ureq::Agent,
}

impl Default for Web {
    fn default() -> Self {
        let config = || {
            let config = ureq::Agent::config_builder().max_redirects(0).http_status_as_error(false);
            config.https_only(true).user_agent("SCToolBox")
        };
        let (agent, soon) = (config().timeout_global(Some(Duration::from_secs(60))), Some(Duration::from_secs(20)));
        let patient = config().timeout_resolve(soon).timeout_connect(soon).timeout_recv_response(soon);
        // Nobody waits for a connection that stands still, but its thread does.
        // A download that takes longer goes on with another connection.
        let patient = patient.timeout_recv_body(Some(Duration::from_secs(15 * 60)));
        Self { agent: agent.build().into(), patient: patient.build().into() }
    }
}

fn headers(answer: &ureq::http::Response<ureq::Body>) -> Vec<(String, String)> {
    let text = |value: &ureq::http::HeaderValue| value.to_str().ok().map(String::from);
    answer.headers().iter().filter_map(|(name, value)| Some((name.to_string(), text(value)?))).collect()
}

impl Http for Web {
    fn open(&self, request: &Request) -> Result<Opened, HostError> {
        let call = self.patient.get(request.url.as_str());
        let call = request.headers.iter().fold(call, |call, (name, value)| call.header(name, value));
        let answer = call.call().map_err(HostError::failed)?;
        let (status, headers) = (answer.status().as_u16(), headers(&answer));
        Ok(Opened { status, headers, body: Box::new(answer.into_body().into_reader()) })
    }

    fn send(&self, request: &Request) -> Result<Response, HostError> {
        let url = request.url.as_str();
        let sent = if request.post {
            let call =
                request.headers.iter().fold(self.agent.post(url), |call, (name, value)| call.header(name, value));
            call.send(request.body.as_str())
        } else {
            request.headers.iter().fold(self.agent.get(url), |call, (name, value)| call.header(name, value)).call()
        };
        let mut answer = sent.map_err(HostError::failed)?;
        let headers = headers(&answer);
        let mut body = Vec::new();
        let read = answer.body_mut().as_reader().take(request.limit + 1).read_to_end(&mut body);
        read.map_err(HostError::failed)?;
        if body.len() as u64 > request.limit {
            return Err(HostError::new(ErrorKind::Limit, format!("the answer is over {} bytes", request.limit)));
        }
        Ok(Response { status: answer.status().as_u16(), headers, body })
    }
}

const LIMIT: u64 = 8 << 20;
const REDIRECTS: usize = 5;

pub struct Net(pub Arc<dyn Http>);

impl Module for Net {
    fn name(&self) -> &'static str {
        "net"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "net.fetch",
            describe: |params| {
                only_keys(params, &["hosts"])?;
                let hosts = check_hosts(params)?;
                Ok(Text::new("net_fetch").with("hosts", hosts.join(", ")))
            },
            risk: |_| Risk::Medium,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "fetch", needs: Some("net.fetch") }]
    }

    fn call(&self, _op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let bad = |error: url::ParseError| HostError::invalid(error.to_string());
        let mut headers = Vec::new();
        for (name, value) in args["headers"].as_object().into_iter().flatten() {
            let value = value.as_str().ok_or_else(|| HostError::invalid("headers are texts"))?;
            if name.eq_ignore_ascii_case("host") || name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
                return Err(HostError::invalid(format!("the header {name:?} can't be set")));
            }
            headers.push((name.clone(), value.to_string()));
        }
        let post = match args["method"].as_str() {
            None | Some("GET") => false,
            Some("POST") => true,
            Some(other) => return Err(HostError::invalid(format!("{other} is not GET or POST"))),
        };
        let body = args["body"].as_str().unwrap_or_default().to_string();
        let request = Request { url: Url::parse(text(args, "url")?).map_err(bad)?, post, headers, body, limit: LIMIT };
        let (url, answer) = follow(&*self.0, request, &caller.grants)?;
        let headers: Map<_, _> = answer.headers.into_iter().map(|(name, value)| (name, Json::String(value))).collect();
        let text = String::from_utf8_lossy(&answer.body);
        let mut value = json!({ "status": answer.status, "url": url.as_str(), "headers": headers, "text": text });
        if matches!(text, std::borrow::Cow::Owned(_)) {
            value["bytes"] = BASE64.encode(&answer.body).into();
        }
        Ok(value)
    }
}

/// Sends it and follows redirects, each only to a host in `grants`. Returns
/// where the answer came from.
pub(crate) fn follow(http: &dyn Http, mut request: Request, grants: &[Json]) -> Result<(Url, Response), HostError> {
    for _ in 0..=REDIRECTS {
        host_allowed(&request.url, grants)?;
        let answer = http.send(&request)?;
        let location = answer.headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("location"));
        let Some((_, location)) = location.filter(|_| (300..400).contains(&answer.status)) else {
            return Ok((request.url, answer));
        };
        let next = request.url.join(location).map_err(|error| HostError::invalid(error.to_string()))?;
        // What was meant for one host is not for another.
        if next.host() != request.url.host() {
            request.headers.clear();
        }
        (request.url, request.post) = (next, false);
        request.body.clear();
    }
    Err(HostError::failed("too many redirects"))
}

/// `hosts` of a manifest's entry: names, or `*.` with a name of at least two
/// parts.
pub(super) fn check_hosts(params: &Json) -> Result<Vec<&str>, String> {
    let hosts = strings(params, "hosts")?;
    for host in &hosts {
        let name = host.strip_prefix("*.").unwrap_or(host);
        let domain = matches!(Host::parse(name), Ok(Host::Domain(parsed)) if parsed == name);
        if !domain || !name.contains('.') || name.contains('*') {
            return Err(format!("bad host {host:?}"));
        }
    }
    Ok(hosts)
}

pub(crate) fn host_allowed(url: &Url, grants: &[Json]) -> Result<(), HostError> {
    let denied = || HostError::denied(format!("{url} is not among the hosts in the manifest"));
    let Some(Host::Domain(host)) = url.host() else { return Err(denied()) };
    if url.scheme() != "https" || url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err(denied());
    }
    let fits = |allowed: &&str| match allowed.strip_prefix("*.") {
        Some(parent) => host.strip_suffix(parent).is_some_and(|rest| rest.ends_with('.')),
        None => host == *allowed,
    };
    let allowed = grants.iter().any(|grant| check_hosts(grant).is_ok_and(|hosts| hosts.iter().any(fits)));
    if allowed { Ok(()) } else { Err(denied()) }
}
