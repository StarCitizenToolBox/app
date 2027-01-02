//! What a browser gets that comes without TLS, as from the QR code: one page of
//! the app's that says what the browser will warn about and where to tap.

use super::{Hub, dress, files, is_only, plain};
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode, header};

/// The words on that page.
#[derive(Clone, Debug)]
pub struct LandingTexts {
    pub title: String,
    /// `{address}` is where the warning has to be about.
    pub why: String,
    /// What to tap, by browser.
    pub safari: String,
    pub chrome: String,
    pub firefox: String,
    /// Inside of another app, which may have no way past the warning.
    pub inside: String,
    pub others: String,
    pub button: String,
}

impl Default for LandingTexts {
    fn default() -> Self {
        Self {
            title: "Your browser will warn you now".into(),
            why: "The connection to {address} is encrypted, but the certificate is SCToolBox's own.".into(),
            safari: "Tap \"Show Details\", then \"visit this website\".".into(),
            chrome: "Tap \"Advanced\", then \"Proceed\".".into(),
            firefox: "Tap \"Advanced\", then \"Accept the Risk and Continue\".".into(),
            inside: "Open this page in Safari or Chrome first.".into(),
            others: "Another browser?".into(),
            button: "Continue".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Browser {
    Safari,
    Chrome,
    Firefox,
    /// Of an app that reads QR codes, for one.
    Inside,
}

fn browser(headers: &HeaderMap) -> Browser {
    let agent = headers.get(header::USER_AGENT).and_then(|agent| agent.to_str().ok()).unwrap_or_default();
    let has = |parts: &[&str]| parts.iter().any(|part| agent.contains(part));
    if has(&["MicroMessenger", " QQ/", "Weibo", "AliApp", "DingTalk", " Line/", "FBAN", "FBAV", "Instagram"]) {
        Browser::Inside
    } else if has(&["Firefox/", "FxiOS"]) {
        Browser::Firefox
    } else if has(&["iPhone", "iPad", "Macintosh"]) && !has(&["CriOS", "EdgiOS", "Chrome/"]) {
        Browser::Safari
    } else {
        Browser::Chrome
    }
}

impl Hub {
    pub(super) fn landing(&self, request: &Request<Body>) -> Response<Body> {
        let mut response = self.lead(request);
        let policy = "default-src 'none'; style-src 'self'; script-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
        dress(response.headers_mut(), policy, false);
        response
    }

    fn lead(&self, request: &Request<Body>) -> Response<Body> {
        let headers = request.headers();
        if !self.is_meant(request) {
            return plain(StatusCode::MISDIRECTED_REQUEST);
        }
        let origin = format!("http://{}", self.host);
        if headers.contains_key(header::ORIGIN) && !is_only(headers, &header::ORIGIN, &origin) {
            return plain(StatusCode::FORBIDDEN);
        }
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return plain(StatusCode::METHOD_NOT_ALLOWED);
        }
        match request.uri().path() {
            "/" | "/~/" => {}
            "/~/landing.js" => return files::whole("landing.js", include_str!("landing.js")),
            "/~/landing.css" => return files::whole("landing.css", include_str!("landing.css")),
            _ => return plain(StatusCode::NOT_FOUND),
        }
        let pairing = (self.opening.texts)();
        let texts = pairing.landing;
        let own = match browser(headers) {
            Browser::Safari => &texts.safari,
            Browser::Chrome => &texts.chrome,
            Browser::Firefox => &texts.firefox,
            Browser::Inside => &texts.inside,
        };
        let words = [
            ("language", pairing.language),
            ("own", own.clone()),
            ("title", texts.title),
            ("why", texts.why),
            ("safari", texts.safari),
            ("chrome", texts.chrome),
            ("firefox", texts.firefox),
            ("others", texts.others),
            ("button", texts.button),
            // Last: it is in one of the texts.
            ("address", self.host.clone()),
        ];
        files::filled("landing.html", include_str!("landing.html"), &words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn browsers_are_told_apart() {
        let told = |agent: &'static str| {
            browser(&HeaderMap::from_iter([(header::USER_AGENT, HeaderValue::from_static(agent))]))
        };
        let phone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko)";
        assert_eq!(
            told("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Version/18.0 Mobile/15E148 Safari/604.1"),
            Browser::Safari
        );
        assert_eq!(
            told("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Version/18.0 Safari/605.1.15"),
            Browser::Safari
        );
        assert_eq!(told("Mozilla/5.0 (iPhone) CriOS/140.0 Mobile/15E148 Safari/604.1"), Browser::Chrome);
        assert_eq!(told("Mozilla/5.0 (Linux; Android 15; K) Chrome/140.0.0.0 Mobile Safari/537.36"), Browser::Chrome);
        assert_eq!(told("Mozilla/5.0 (Android 15; Mobile; rv:140.0) Gecko/140.0 Firefox/140.0"), Browser::Firefox);
        assert_eq!(told("Mozilla/5.0 (Linux; Android 15) Chrome/126 MicroMessenger/8.0.50"), Browser::Inside);
        assert_eq!(told(phone), Browser::Safari);
    }
}
