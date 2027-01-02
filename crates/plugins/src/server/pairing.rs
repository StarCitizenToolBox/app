//! Letting a device in: the app shows a QR code and six digits, and the device
//! that has either gets a token. The plugin sees none of it.

use super::{Change, DEVICES, Device, Hub, clock, files, hash, hex, lock, random};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Of everybody together: anyone in the network can try.
const WRONG: u8 = 5;
/// A device's token is checked here; its browser only has to keep the cookie
/// for long enough.
const COOKIE_AGE: u64 = 400 * super::DAY;

#[derive(Clone, Debug, PartialEq)]
pub enum PairState {
    Waiting,
    /// With the device's name.
    Paired(String),
    Expired,
    /// Somebody tried other codes until this one didn't count any more.
    Guessed,
    /// The server was turned off.
    Off,
}

/// The one code that counts.
pub(super) struct Code {
    serial: u64,
    /// The secret in the QR code.
    secret: String,
    digits: String,
    until: Instant,
    wrong: u8,
    tries: HashMap<IpAddr, Instant>,
    state: PairState,
}

/// There are as many devices as there can be.
#[derive(Debug)]
pub struct Full;

/// A code that counts while this is there.
pub struct Pairing {
    hub: Arc<Hub>,
    serial: u64,
    until: Instant,
    /// For the QR code: of the page that explains the warning, which hands the
    /// secret on without sending it. Never to be written down.
    pub url: String,
    /// For who can't scan it.
    pub digits: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum Try {
    Secret(String),
    Code(String),
}

impl Pairing {
    pub(super) fn open(hub: Arc<Hub>) -> Result<Self, Full> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        if lock(&hub.devices).iter().filter(|device| !device.expired()).count() >= DEVICES {
            return Err(Full);
        }
        // Without random numbers there is no code that counts.
        let (secret, digits, state) = match (random::<16>(), digits()) {
            (Ok(secret), Ok(digits)) => (URL_SAFE_NO_PAD.encode(secret), digits, PairState::Waiting),
            _ => (String::new(), String::new(), PairState::Expired),
        };
        let until = Instant::now() + hub.opening.times.code;
        let url = format!("http://{}/~/#{secret}", hub.host);
        let code = Code { serial, secret, digits: digits.clone(), until, wrong: 0, tries: HashMap::new(), state };
        *lock(&hub.code) = Some(code);
        Ok(Self { hub, serial, until, url, digits })
    }

    pub fn state(&self) -> PairState {
        if self.hub.off.load(Ordering::Acquire) {
            return PairState::Off;
        }
        let mut code = lock(&self.hub.code);
        let own = code.as_mut().filter(|code| code.serial == self.serial);
        own.map_or(PairState::Expired, |code| {
            code.look();
            code.state.clone()
        })
    }

    pub fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// Where the page for the digits is: `http://192.168.1.5:47800`. The code
    /// is not in it.
    pub fn address(&self) -> String {
        format!("http://{}", self.hub.host)
    }

    pub fn port(&self) -> u16 {
        self.hub.opening.address.port()
    }

    /// Somebody gave a wrong one.
    pub fn wrong(&self) -> bool {
        lock(&self.hub.code).as_ref().is_some_and(|code| code.serial == self.serial && code.wrong > 0)
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        let mut code = lock(&self.hub.code);
        if code.as_ref().is_some_and(|code| code.serial == self.serial) {
            *code = None;
        }
    }
}

/// Six, each number as likely as the others.
fn digits() -> std::io::Result<String> {
    loop {
        let number = u32::from_le_bytes(random()?);
        if number < u32::MAX - u32::MAX % 1_000_000 {
            return Ok(format!("{:06}", number % 1_000_000));
        }
    }
}

impl Code {
    fn look(&mut self) {
        if self.state == PairState::Waiting && Instant::now() >= self.until {
            self.state = PairState::Expired;
        }
    }

    /// Whether this lets a device in; then nothing else will. Hashes are
    /// compared, so that the time it takes says nothing.
    fn check(&mut self, given: &Try, from: IpAddr, retry: Duration) -> Result<(), &'static str> {
        self.look();
        if self.state != PairState::Waiting {
            return Err("closed");
        }
        let time = Instant::now();
        if self.tries.get(&from).is_some_and(|last| time < *last + retry) {
            return Err("wait");
        }
        self.tries.insert(from, time);
        let same = match given {
            Try::Secret(secret) => hash(secret) == hash(&self.secret),
            Try::Code(digits) => hash(digits) == hash(&self.digits),
        };
        if same {
            return Ok(());
        }
        self.wrong += 1;
        if self.wrong >= WRONG {
            self.state = PairState::Guessed;
        }
        Err("wrong")
    }
}

impl Hub {
    pub(super) async fn pair(&self, request: Request<Body>, from: IpAddr, before: Option<String>) -> Response<Body> {
        let name = name(request.headers());
        // With this type a browser asks first when another page sends it.
        if !super::is_only(request.headers(), &header::CONTENT_TYPE, "application/json") {
            return super::plain(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let body = tokio::time::timeout(self.opening.times.head, axum::body::to_bytes(request.into_body(), 256)).await;
        let given: Option<Try> = body.ok().and_then(Result::ok).and_then(|body| serde_json::from_slice(&body).ok());
        let Some(given) = given else { return super::plain(StatusCode::BAD_REQUEST) };
        match self.let_in(&given, from, before.as_deref(), &name) {
            Ok(token) => {
                // Lax: a browser counts the way from the app's page without TLS as one
                // from another site. What acts looks at the origin as well.
                let cookie =
                    format!("{}={token}; Path=/; Max-Age={COOKIE_AGE}; Secure; HttpOnly; SameSite=Lax", self.cookie);
                let mut response = files::whole("json.json", "{}");
                if let Ok(cookie) = HeaderValue::from_str(&cookie) {
                    response.headers_mut().insert(header::SET_COOKIE, cookie);
                }
                (self.opening.told)(Change::Devices);
                response
            }
            Err(problem) => {
                let mut response = files::whole("json.json", format!("{{\"problem\":\"{problem}\"}}"));
                let wait = problem == "wait";
                *response.status_mut() = if wait { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::FORBIDDEN };
                response
            }
        }
    }

    /// The new device's token. `before`: the device it already is, which this
    /// takes the place of.
    fn let_in(&self, given: &Try, from: IpAddr, before: Option<&str>, name: &str) -> Result<String, &'static str> {
        // Held until the device is in: of two at once one comes too late.
        let mut code = lock(&self.code);
        let code = code.as_mut().ok_or("closed")?;
        code.check(given, from, self.opening.times.retry)?;
        let (token, id) = random::<32>().and_then(|token| Ok((token, random::<8>()?))).map_err(|_| "closed")?;
        let (token, time) = (URL_SAFE_NO_PAD.encode(token), clock());
        {
            let mut devices = lock(&self.devices);
            devices.retain(|device| before != Some(device.id.as_str()) && !device.expired());
            if devices.len() >= DEVICES {
                return Err("closed");
            }
            devices.push(Device { id: hex(&id), name: name.into(), hash: hash(&token), first: time, last: time });
        }
        if let Some(before) = before {
            self.close_all(Some(before), super::socket::RELOAD);
        }
        code.state = PairState::Paired(name.into());
        Ok(token)
    }

    /// What an unpaired device gets, whatever it asks for.
    pub(super) fn pairing_page(&self) -> Response<Body> {
        let texts = (self.opening.texts)();
        let words = [
            ("language", texts.language),
            ("title", texts.title),
            ("hint", texts.hint),
            ("button", texts.button),
            ("wrong", texts.wrong),
            ("closed", texts.closed),
            ("wait", texts.wait),
            ("offline", texts.offline),
        ];
        files::filled("pair.html", include_str!("pair.html"), &words)
    }
}

/// What a browser says it is, in words of ours: nothing of it is shown as it
/// came.
fn name(headers: &HeaderMap) -> String {
    let agent = headers.get(header::USER_AGENT).and_then(|agent| agent.to_str().ok()).unwrap_or_default();
    let first =
        |names: &[(&str, &'static str)]| names.iter().find(|(part, _)| agent.contains(part)).map(|(_, name)| *name);
    let system = first(&[
        ("iPhone", "iPhone"),
        ("iPad", "iPad"),
        ("Android", "Android"),
        ("Windows", "Windows"),
        // An iPad asks for the pages of a Mac.
        ("Macintosh", "Mac / iPad"),
        ("Linux", "Linux"),
    ]);
    let browser = first(&[
        ("Edg", "Edge"),
        ("Firefox", "Firefox"),
        ("FxiOS", "Firefox"),
        ("SamsungBrowser", "Samsung Internet"),
        ("CriOS", "Chrome"),
        ("Chrome", "Chrome"),
        ("Safari", "Safari"),
    ]);
    let parts: Vec<_> = system.into_iter().chain(browser).collect();
    if parts.is_empty() { "?".into() } else { parts.join(" · ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_has_a_name_of_ours() {
        let named = |agent: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::USER_AGENT, HeaderValue::from_static(agent));
            name(&headers)
        };
        let phone = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1";
        assert_eq!(named(phone), "iPhone · Safari");
        let android = "Mozilla/5.0 (Linux; Android 14; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36";
        assert_eq!(named(android), "Android · Chrome");
        assert_eq!(named("<b>you won</b>"), "?");
    }

    #[test]
    fn digits_are_six() {
        for _ in 0..50 {
            let digits = digits().unwrap();
            assert!(digits.len() == 6 && digits.bytes().all(|digit| digit.is_ascii_digit()), "{digits}");
        }
    }
}
