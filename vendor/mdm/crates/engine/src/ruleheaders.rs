//! The headers a site rule adds to a download's requests (Options → Connection → Site rules,
//! #1778): asked for each address as a request goes there, a redirect's too, and kept apart from
//! the download's own headers (`Request::headers`), so each request carries what the rules say
//! for its own address.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use url::Url;

use crate::cookies::CookieJar;

/// What the rules add to a request to one address. `plain`: the names among them that go over
/// plain HTTP wherever the request came from, by the user's choice in the rule.
#[derive(Clone, Default)]
pub struct Ruled {
    pub headers: HeaderMap,
    pub plain: Vec<HeaderName>,
}

impl From<HeaderMap> for Ruled {
    fn from(headers: HeaderMap) -> Ruled {
        Ruled {
            headers,
            plain: Vec::new(),
        }
    }
}

/// What the site rules add to a request, by its address (`Options::rule_headers`). A User-Agent
/// among the headers is sent there in place of the download's.
#[derive(Clone)]
pub struct RuleHeaders {
    at: Arc<dyn Fn(&Url) -> Ruled + Send + Sync>,
    /// The user's own choices for this download, which come before the rules' of their names.
    chosen: Vec<HeaderName>,
    /// The download's address was itself named over HTTPS ([`RuleHeaders::after_https`]).
    secure: bool,
    /// A request of this job was refused (401 or 403) that went without something the rules
    /// have ([`RuleHeaders::answered`]).
    kept_back: Arc<AtomicBool>,
}

/// Never the headers: they can be credentials.
impl std::fmt::Debug for RuleHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuleHeaders")
            .field("chosen", &self.chosen)
            .finish_non_exhaustive()
    }
}

impl RuleHeaders {
    /// `at` gives the headers the rules add to a request to an address. `secure`: what named the
    /// download's address (a page, a link's page, a playlist) came over HTTPS, so its first
    /// request counts as one that came from there ([`for_connection`]). Asked of every caller:
    /// one that left it out would send a sign-in the user didn't choose to send.
    pub fn new<R: Into<Ruled>>(
        at: impl Fn(&Url) -> R + Send + Sync + 'static,
        secure: bool,
    ) -> RuleHeaders {
        RuleHeaders {
            at: Arc::new(move |url| at(url).into()),
            chosen: Vec::new(),
            secure,
            kept_back: Default::default(),
        }
    }

    /// The same, once it shows that the way to the address was HTTPS (`secure`): a video's page,
    /// a stopped download's saved state. Never the other way round.
    pub fn after_https(mut self, secure: bool) -> RuleHeaders {
        self.secure |= secure;
        self
    }

    /// Whether the way to the download's address counts as HTTPS ([`RuleHeaders::new`]).
    pub(crate) fn secure(&self) -> bool {
        self.secure
    }

    /// Whether this job was refused a request that went without something the rules have, for
    /// its connection's sake: the refusal is then told as that ([`crate::Error::RuleKeptBack`]).
    pub fn kept_back(&self) -> bool {
        self.kept_back.load(Ordering::Relaxed)
    }

    /// The same rules for a job of its own: another's refusals don't count for it.
    pub(crate) fn for_a_job(&self) -> RuleHeaders {
        RuleHeaders {
            kept_back: Default::default(),
            ..self.clone()
        }
    }

    /// A request got `status` with the answer's `headers`; `kept_back`: it went without something
    /// the rules have. A refusal is remembered for the job, a bot check's never: a sign-in needn't
    /// help there. Its later requests don't take that back: a refused download is
    /// asked for again in other ways, and one that fails before it gets there says nothing about
    /// the refusal, which stays the error told.
    pub(crate) fn answered(
        &self,
        status: reqwest::StatusCode,
        headers: &HeaderMap,
        kept_back: bool,
    ) {
        let sign_in =
            matches!(status.as_u16(), 401 | 403) && !crate::download::is_bot_check(status, headers);
        if kept_back && sign_in {
            self.kept_back.store(true, Ordering::Relaxed);
        }
    }

    /// The download was let through: a refusal after this has its own reason.
    pub(crate) fn let_through(&self) {
        self.kept_back.store(false, Ordering::Relaxed);
    }

    /// The user chose this download's own `name`: no rule's replaces it.
    pub fn keep_own(&mut self, name: HeaderName) {
        if !self.chosen.contains(&name) {
            self.chosen.push(name);
        }
    }

    /// What the rules add to a request to `url` whose own headers are `own`. A header of the
    /// user's choice comes first where the request still carries it; the User-Agent, which the
    /// options may hold instead, always.
    pub(crate) fn at(&self, url: &Url, own: &HeaderMap) -> Ruled {
        let mut add = (self.at)(url);
        for name in &self.chosen {
            if *name == header::USER_AGENT || own.contains_key(name) {
                add.headers.remove(name);
            }
        }
        add
    }

    /// The User-Agent the rules give requests to `url`, unless the user chose another.
    pub fn agent_at(&self, url: &Url) -> Option<HeaderValue> {
        self.at(url, &HeaderMap::new())
            .headers
            .remove(header::USER_AGENT)
    }

    /// Whether the rules add anything at either end of a redirect: such a redirect is followed
    /// by hand, its next request made with the headers of its own address.
    pub(crate) fn touch(&self, from: &Url, to: &Url) -> bool {
        !(self.at)(from).headers.is_empty() || !(self.at)(to).headers.is_empty()
    }
}

/// A request to `url` about to go with `own` headers: those headers with the rules' for `url`.
/// The cookies go through the download's jar (`CookieJar::ready`); a rule's Cookie takes the
/// place of the own one, beside the jar's. `secure`: as in [`split`]. Also whether it goes
/// without something the rules have ([`RuleHeaders::answered`]).
pub(crate) fn dress(
    rules: Option<&RuleHeaders>,
    url: &Url,
    own: &HeaderMap,
    jar: Option<&CookieJar>,
    secure: bool,
) -> (HeaderMap, bool) {
    let (mut out, ruled, kept_back) = split(rules, url, own, jar, secure);
    if let Some(jar) = jar {
        jar.ready(url, &mut out, false);
    }
    put(ruled, url, &mut out, jar);
    (out, kept_back)
}

/// What the rules add (`ruled`) to a request to `url`, as it goes on that kind of connection.
/// `secure`: this request, or an earlier one it was redirected from, went over HTTPS. As
/// everywhere in MDM, credentials then don't go over plain HTTP, a rule's neither, unless the
/// user chose so in the rule ([`Ruled::plain`]). Its other headers do, and so does everything
/// where the way was plain HTTP from its start. Also whether anything stayed behind.
pub fn for_connection(ruled: Ruled, url: &Url, secure: bool) -> (HeaderMap, bool) {
    let mut out = ruled.headers;
    if !secure || url.scheme() == "https" {
        return (out, false);
    }
    let had = out.len();
    let chosen: Vec<_> = ruled
        .plain
        .into_iter()
        .filter_map(|name| out.get(&name).cloned().map(|value| (name, value)))
        .collect();
    crate::download::drop_credentials(&mut out);
    out.extend(chosen);
    let kept_back = out.len() < had;
    (out, kept_back)
}

/// The first half of [`dress`], before the request's cookies are looked at: its own headers,
/// without a Cookie a rule replaces, and what the rules add ([`put`] puts it on).
/// `secure`: as in [`for_connection`]. Also whether anything of the rules' stayed behind.
pub(crate) fn split(
    rules: Option<&RuleHeaders>,
    url: &Url,
    own: &HeaderMap,
    jar: Option<&CookieJar>,
    secure: bool,
) -> (HeaderMap, HeaderMap, bool) {
    let mut own = own.clone();
    let ruled = rules.map(|r| r.at(url, &own)).unwrap_or_default();
    let secure =
        secure || rules.is_some_and(|r| r.secure) || jar.is_some_and(CookieJar::went_secure);
    let (ruled, kept_back) = for_connection(ruled, url, secure);
    if ruled.contains_key(header::COOKIE) {
        own.remove(header::COOKIE);
    }
    (own, ruled, kept_back)
}

/// Puts what the rules add (`split`) on a request to `url`. A rule's Cookie goes with the jar's,
/// a server's newer value first, and is never given to the jar, which would send it to every
/// port and path of the host.
pub(crate) fn put(ruled: HeaderMap, url: &Url, out: &mut HeaderMap, jar: Option<&CookieJar>) {
    for (name, value) in &ruled {
        out.insert(name, value.clone());
    }
    let Some(kept) = ruled.get(header::COOKIE).and_then(|_| jar?.header_for(url)) else {
        return;
    };
    let text = |v: &HeaderValue| String::from_utf8_lossy(v.as_bytes()).into_owned();
    let name = |c: &str| c.split('=').next().unwrap_or_default().trim().to_owned();
    let kept = text(&kept);
    let known: Vec<String> = kept.split(';').map(name).collect();
    let rule = text(&ruled[header::COOKIE]);
    let mut all: Vec<&str> = rule
        .split(';')
        .map(str::trim)
        .filter(|c| !c.is_empty() && !known.contains(&name(c)))
        .collect();
    all.push(&kept);
    if let Ok(v) = HeaderValue::from_bytes(all.join("; ").as_bytes()) {
        out.insert(header::COOKIE, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn map(list: &[(&'static str, &'static str)]) -> HeaderMap {
        list.iter()
            .map(|(n, v)| (HeaderName::from_static(n), HeaderValue::from_static(v)))
            .collect()
    }

    /// Rules for `ruled.test` (any scheme and port) only.
    fn rules(list: &'static [(&'static str, &'static str)]) -> RuleHeaders {
        RuleHeaders::new(
            move |url| match url.host_str() {
                Some("ruled.test") => map(list),
                _ => HeaderMap::new(),
            },
            false,
        )
    }

    fn text(h: &HeaderMap, name: &str) -> String {
        h.get(name).map_or("-", |v| v.to_str().unwrap()).to_owned()
    }

    const ALL: &[(&str, &str)] = &[
        ("authorization", "Bearer rule"),
        ("cookie", "k=rule"),
        ("referer", "https://rule.test/"),
        ("user-agent", "Rule/1"),
        ("x-key", "rule"),
    ];

    #[test]
    fn each_address_gets_its_own() {
        let r = rules(ALL);
        let own = map(&[("referer", "https://own.test/"), ("x-own", "1")]);
        let there = dress(Some(&r), &u("https://ruled.test/f"), &own, None, false).0;
        for (name, value) in ALL {
            assert_eq!(text(&there, name), *value);
        }
        assert_eq!(text(&there, "x-own"), "1");
        let elsewhere = dress(Some(&r), &u("https://other.test/f"), &own, None, false).0;
        assert_eq!(elsewhere, own);
    }

    #[test]
    fn the_users_own_choice_comes_first() {
        let mut r = rules(ALL);
        for name in [header::AUTHORIZATION, header::USER_AGENT] {
            r.keep_own(name);
        }
        let url = u("https://ruled.test/f");
        let own = map(&[("authorization", "Bearer own")]);
        let sent = dress(Some(&r), &url, &own, None, false).0;
        assert_eq!(text(&sent, "authorization"), "Bearer own");
        assert_eq!(text(&sent, "user-agent"), "-", "the options hold it");
        assert_eq!(text(&sent, "x-key"), "rule");
        // Its own login stayed with its site: the rule's is this one's.
        let sent = dress(Some(&r), &url, &HeaderMap::new(), None, false).0;
        assert_eq!(text(&sent, "authorization"), "Bearer rule");
        assert_eq!(r.agent_at(&url), None);
    }

    #[test]
    fn credentials_stay_off_plain_http_after_https() {
        let r = rules(ALL);
        let own = HeaderMap::new();
        let plain = u("http://ruled.test/f");
        let first = dress(Some(&r), &plain, &own, None, false).0;
        assert_eq!(text(&first, "authorization"), "Bearer rule");
        let jar = CookieJar::new();
        jar.note(&u("https://ruled.test/"));
        for sent in [
            dress(Some(&r), &plain, &own, None, true).0,
            dress(Some(&r), &plain, &own, Some(&jar), false).0,
        ] {
            assert_eq!(text(&sent, "authorization"), "-");
            assert_eq!(text(&sent, "cookie"), "-");
            assert_eq!(text(&sent, "x-key"), "rule");
        }
    }

    /// The user's choice in the rule: what it names goes over plain HTTP after HTTPS too, the
    /// rest still doesn't, and a download named over HTTPS counts from its first request.
    #[test]
    fn the_users_choice_goes_over_plain_http_too() {
        let choice = |plain: &'static [HeaderName]| {
            let at = move |_: &Url| Ruled {
                headers: map(ALL),
                plain: plain.to_vec(),
            };
            RuleHeaders::new(at, false)
        };
        let plain = u("http://ruled.test/f");
        for (chosen, cookie, login, kept_back) in [
            (&[][..], "-", "-", true),
            (&[header::COOKIE][..], "k=rule", "-", true),
            (
                &[header::COOKIE, header::AUTHORIZATION][..],
                "k=rule",
                "Bearer rule",
                false,
            ),
        ] {
            for (r, secure) in [
                (choice(chosen), true),
                (choice(chosen).after_https(true), false),
            ] {
                let (sent, without) = dress(Some(&r), &plain, &HeaderMap::new(), None, secure);
                assert_eq!(text(&sent, "cookie"), cookie);
                assert_eq!(text(&sent, "authorization"), login);
                assert_eq!(text(&sent, "x-key"), "rule");
                assert_eq!(without, kept_back);
                assert!(!r.kept_back(), "only once refused");
                r.answered(reqwest::StatusCode::OK, &HeaderMap::new(), without);
                assert!(!r.kept_back());
                let challenge = map(&[("cf-mitigated", "challenge")]);
                r.answered(reqwest::StatusCode::FORBIDDEN, &challenge, without);
                assert!(!r.kept_back(), "a bot check's refusal is its own");
                r.answered(reqwest::StatusCode::FORBIDDEN, &HeaderMap::new(), without);
                assert_eq!(r.kept_back(), kept_back);
                // Its next request over HTTPS carries everything again.
                let sent = dress(
                    Some(&r),
                    &u("https://ruled.test/f"),
                    &HeaderMap::new(),
                    None,
                    secure,
                )
                .0;
                assert_eq!(text(&sent, "authorization"), "Bearer rule");
                // That doesn't take the refusal's reason back, nor does it pass to another job.
                r.answered(reqwest::StatusCode::FORBIDDEN, &HeaderMap::new(), false);
                assert_eq!(r.kept_back(), kept_back);
                assert!(!r.for_a_job().kept_back());
                r.let_through();
                assert!(!r.kept_back());
            }
        }
    }

    /// A rule's Cookie goes with the servers' newer ones and never into the jar, whose cookies
    /// go to every port and path of a host.
    #[test]
    fn a_rules_cookie_stays_out_of_the_jar() {
        let r = rules(&[("cookie", "k=rule; sid=old")]);
        let jar = CookieJar::new();
        let url = u("http://ruled.test/f");
        let mut set = HeaderMap::new();
        set.insert(header::SET_COOKIE, "sid=new; Path=/".parse().unwrap());
        jar.take(&set, &url);
        let sent = dress(
            Some(&r),
            &url,
            &map(&[("cookie", "own=1")]),
            Some(&jar),
            false,
        )
        .0;
        assert_eq!(text(&sent, "cookie"), "k=rule; sid=new");
        assert_eq!(jar.header_for(&url).unwrap(), "sid=new");
    }
}
