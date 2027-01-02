//! FileKeeper (`filekeeper.net`), an XFileSharing-based file host.
//!
//! A FileKeeper link (`https://filekeeper.net/<12-char-code>[/<filename>]`) redirects to
//! `/download?f=<slug>`, whose HTML holds a `<div id="download-countdown" ...>` element carrying
//! `data-countdown`, `data-code`, `data-dl-token`, `data-rand`, `data-referer`, `data-method`,
//! `data-has-password`, and `data-has-captcha`.
//!
//! Waiting `data-countdown` seconds (typically 5 s) and posting `op=download2` with those fields
//! back to the `/download?f=...` URL returns a `302 Found` redirect straight to the direct file on
//! the storage CDN (`*.fetchio.cc/f/...`).
//!
//! Pages that require a captcha (`data-has-captcha="true"`) or a password
//! (`data-has-password="true"`) are refused as [`Refusal::NeedsBrowser`].

use std::time::Duration;

use url::Url;

use super::{PageSays, Refusal};
use crate::html;

/// The site's name, as the interface says it.
const NAME: &str = "FileKeeper";

/// The site's own domain.
const DOMAIN: &str = "filekeeper.net";

/// The storage CDN domain serving signed direct files for FileKeeper.
const CDN_DOMAIN: &str = "fetchio.cc";

/// Upper bound on `data-countdown` so hostile values cannot overflow or stall indefinitely.
const MAX_COUNTDOWN_SECS: u64 = 60;

/// Extra margin added on top of `data-countdown` so the server-side timer has elapsed.
const COUNTDOWN_MARGIN: Duration = Duration::from_millis(500);

/// `host`, lowercase, is `domain` or one of its subdomains.
fn under(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|sub| sub.len() > 1 && sub.ends_with('.'))
}

/// An http(s) address's host, lowercase.
fn host_of(url: &Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https")
        .then(|| url.host_str().map(str::to_ascii_lowercase))
        .flatten()
}

/// One of FileKeeper's own hosts, over http(s).
pub(crate) fn is_site(url: &Url) -> bool {
    host_of(url).is_some_and(|h| under(&h, DOMAIN))
}

/// One of FileKeeper's CDN storage hosts (`*.fetchio.cc`), over http(s).
fn is_cdn_host(url: &Url) -> bool {
    host_of(url).is_some_and(|h| under(&h, CDN_DOMAIN))
}

/// A FileKeeper file code: 12 lowercase ASCII letters and digits.
fn is_code(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Whether `url` is a FileKeeper file link (`/<code >[/<name>]`) or its `/download?f=...` page.
fn is_file_page(url: &Url) -> bool {
    if !is_site(url) {
        return false;
    }
    let Some(mut parts) = url.path_segments() else {
        return false;
    };
    let first = parts.next().unwrap_or("");
    if is_code(first) {
        return true;
    }
    first == "download" && url.query_pairs().any(|(k, v)| k == "f" && !v.is_empty())
}

/// File name carried in a FileKeeper link (`/<12-char-code>/<filename>`).
pub(crate) fn name_in_address(url: &Url) -> Option<String> {
    if !is_site(url) {
        return None;
    }
    let mut parts = url.path_segments()?.filter(|s| !s.is_empty());
    let code = parts.next()?;
    let name = parts.next()?;
    if !is_code(code) || parts.next().is_some() || name.is_empty() {
        return None;
    }
    Some(name.to_owned())
}

/// `a` and `b` are both on FileKeeper's own domain (never the separate `fetchio.cc` CDN, so
/// FileKeeper cookies and `Authorization` headers are never replayed onto the CDN).
pub(crate) fn same_party(a: &Url, b: &Url) -> bool {
    is_site(a) && is_site(b) && a.port_or_known_default() == b.port_or_known_default()
}

/// `at` is a FileKeeper file/download page: an HTML page without a resolved download is an error,
/// never the file itself.
pub(crate) fn expects_file(at: &Url) -> bool {
    is_file_page(at)
}

/// Signed `fetchio.cc/f/...` URLs carry an expiration timestamp (`ex=...&sig2=...`).
pub(crate) fn expiring(url: &Url) -> bool {
    is_cdn_host(url)
        && url
            .path_segments()
            .and_then(|mut p| p.next())
            .is_some_and(|first| first == "f")
}

/// Origin page for an expired `fetchio.cc` direct link, when known from `pages`.
pub(crate) fn origin(url: &Url, pages: &[Url]) -> Option<Url> {
    if !expiring(url) {
        return None;
    }
    pages.iter().find(|p| is_file_page(p)).cloned()
}

/// The site kept answering its form with the form after the last post.
pub(crate) fn form_refused(at: &Url) -> Option<Refusal> {
    is_site(at).then(|| Refusal::NotTaken {
        site: NAME.to_owned(),
    })
}

/// Parse FileKeeper's `/download?f=...` page (`div#download-countdown`) into a timed `download2`
/// form POST, or a refusal if the page requires a captcha or password.
pub(crate) fn read_page(at: &Url, page: &str) -> PageSays {
    if !is_site(at) {
        return PageSays::Nothing;
    }

    for (_, tag) in html::tags(page, "div") {
        let is_countdown = html::attribute(tag, "id")
            .is_some_and(|id| id.eq_ignore_ascii_case("download-countdown"));
        if !is_countdown {
            continue;
        }

        let has_captcha = html::attribute(tag, "data-has-captcha")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let has_password = html::attribute(tag, "data-has-password")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        if has_captcha || has_password {
            return PageSays::Refused(Refusal::NeedsBrowser {
                site: NAME.to_owned(),
            });
        }

        let code = html::decode(&html::attribute(tag, "data-code").unwrap_or_default());
        let dl_token = html::decode(&html::attribute(tag, "data-dl-token").unwrap_or_default());
        if code.trim().is_empty() || dl_token.trim().is_empty() {
            return PageSays::Nothing;
        }

        let rand = html::decode(&html::attribute(tag, "data-rand").unwrap_or_default());
        let referer = html::decode(&html::attribute(tag, "data-referer").unwrap_or_default());
        let method = html::decode(&html::attribute(tag, "data-method").unwrap_or_default());
        let countdown_secs: u64 = html::attribute(tag, "data-countdown")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(5)
            .min(MAX_COUNTDOWN_SECS);

        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("op", "download2"),
                ("id", code.trim()),
                ("rand", rand.as_str()),
                ("dl_token", dl_token.trim()),
                ("referer", referer.as_str()),
                ("method_free", method.as_str()),
                ("down_direct", "1"),
            ])
            .finish();

        let mut action = at.clone();
        action.set_fragment(None);
        let wait = if countdown_secs == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs(countdown_secs).saturating_add(COUNTDOWN_MARGIN)
        };
        return PageSays::TimedForm { action, body, wait };
    }

    PageSays::Nothing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn sample_page(countdown: &str, extra_attrs: &str) -> String {
        format!(
            r#"<html><body>
            <div id="download-countdown" class="w-full"
                 data-countdown="{countdown}"
                 data-code="lab123456789"
                 data-referer=""
                 data-rand=""
                 data-dl-token="1700000000.5.0123456789abcdef01234567"
                 data-method=""
                 {extra_attrs}>
            </div>
            </body></html>"#
        )
    }

    #[test]
    fn extracts_timed_download2_form_from_countdown_div() {
        let at = url("https://filekeeper.net/download?f=redactedslug");
        let page = sample_page("5", r#"data-has-password="false" data-has-captcha="false""#);
        assert_eq!(
            read_page(&at, &page),
            PageSays::TimedForm {
                action: at.clone(),
                body: "op=download2&id=lab123456789&rand=&dl_token=1700000000.5.0123456789abcdef01234567&referer=&method_free=&down_direct=1".to_owned(),
                wait: Duration::from_millis(5500),
            }
        );
    }

    #[test]
    fn huge_countdown_does_not_overflow_or_panic() {
        let at = url("https://filekeeper.net/download?f=redactedslug");
        let page = sample_page(
            "18446744073709551615",
            r#"data-has-password="false" data-has-captcha="false""#,
        );
        match read_page(&at, &page) {
            PageSays::TimedForm { wait, .. } => {
                assert_eq!(wait, Duration::from_millis(60_500));
            }
            other => panic!("expected TimedForm, got {other:?}"),
        }
    }

    #[test]
    fn refuses_captcha_or_password_pages() {
        let at = url("https://filekeeper.net/download?f=abc");
        let captcha_page = sample_page("5", r#"data-has-password="false" data-has-captcha="true""#);
        assert_eq!(
            read_page(&at, &captcha_page),
            PageSays::Refused(Refusal::NeedsBrowser {
                site: "FileKeeper".to_owned()
            })
        );
        let pw_page = sample_page("5", r#"data-has-password="true" data-has-captcha="false""#);
        assert_eq!(
            read_page(&at, &pw_page),
            PageSays::Refused(Refusal::NeedsBrowser {
                site: "FileKeeper".to_owned()
            })
        );
    }

    #[test]
    fn extracts_filename_from_filekeeper_address() {
        let u = url("https://filekeeper.net/lab123456789/archive.part49.rar");
        assert_eq!(name_in_address(&u), Some("archive.part49.rar".to_owned()));
        assert!(expects_file(&u));
        assert!(expects_file(&url("https://filekeeper.net/download?f=xyz")));
        assert!(!expects_file(&url("https://filekeeper.net/tos.html")));
    }

    #[test]
    fn cdn_is_expiring_and_origin_aware_but_not_same_party() {
        let fk = url("https://filekeeper.net/download?f=xyz");
        let www_fk = url("https://www.filekeeper.net/download?f=xyz");
        let cdn = url("https://edge01.fetchio.cc/f/token123?ex=1798750677&sig2=abc");
        assert!(same_party(&fk, &www_fk));
        assert!(!same_party(&fk, &cdn));
        assert!(!same_party(&cdn, &fk));
        assert!(expiring(&cdn));
        assert_eq!(origin(&cdn, std::slice::from_ref(&fk)), Some(fk));
    }
}
