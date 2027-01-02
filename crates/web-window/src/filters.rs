//! Advertisers and trackers, which pages don't get to: the rules of EasyList
//! and EasyPrivacy (`filters/`), read by Brave's engine for them. Only those
//! for requests; what is left of a page stays as it is.

use adblock::lists::{FilterSet, ParseOptions, RuleTypes};
use anyhow::Result;
use flate2::read::DeflateDecoder;
use std::io::Read;

static PACKED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/filters"));

/// `named` keeps the text of each rule, which translating them needs.
fn rules(named: bool) -> Result<FilterSet> {
    let mut text = String::new();
    DeflateDecoder::new(PACKED).read_to_string(&mut text)?;
    let mut rules = FilterSet::new(named);
    rules.add_filter_list(text, ParseOptions { rule_types: RuleTypes::NetworkOnly, ..ParseOptions::default() });
    Ok(rules)
}

/// Other for other rules, and where they are written differently.
#[cfg(target_os = "linux")]
pub const VERSION: &str = concat!("1-", env!("FILTERS"));

/// In the language of WebKit's content blockers. The few rules it has no words
/// for are left out.
#[cfg(target_os = "linux")]
pub fn for_webkit() -> Result<Vec<u8>> {
    let (rules, _) = rules(true)?.into_content_blocking().map_err(|()| anyhow::anyhow!("rules without their text"))?;
    Ok(serde_json::to_vec(&rules)?)
}

/// Answers for one request at a time.
#[cfg(any(windows, test))]
pub struct Filters(adblock::Engine);

#[cfg(any(windows, test))]
impl Filters {
    pub fn new() -> Result<Self> {
        Ok(Self(adblock::Engine::new_with_filter_set(rules(false)?)))
    }

    /// `kind` as the lists name it: `script`, `image`, `subdocument`.
    pub fn block(&self, url: &str, page: &str, kind: &str, method: &str) -> bool {
        adblock::request::Request::new(url, page, kind, method)
            .is_ok_and(|request| self.0.check_network_request(&request).should_block())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSI: &str = "https://robertsspaceindustries.com/en/";
    const UEX: &str = "https://uexcorp.space/";

    #[test]
    fn trackers_are_blocked_and_what_pages_need_is_not() {
        let filters = Filters::new().unwrap();
        for (page, kind, url) in [
            (RSI, "script", "https://www.googletagmanager.com/gtm.js?id=GTM-1"),
            (RSI, "script", "https://connect.facebook.net/en_US/fbevents.js"),
            (RSI, "script", "https://analytics.tiktok.com/i18n/pixel/events.js"),
            (RSI, "image", "https://alb.reddit.com/rp.gif?id=1"),
            (RSI, "script", "https://www.redditstatic.com/ads/pixel.js"),
            (RSI, "script", "https://googleads.g.doubleclick.net/pagead/id"),
            (UEX, "xhr", "https://www.google-analytics.com/g/collect?v=2"),
            (UEX, "script", "https://static.cloudflareinsights.com/beacon.min.js"),
            (UEX, "script", "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js"),
            (UEX, "script", "https://hm.baidu.com/hm.js?1"),
        ] {
            assert!(filters.block(url, page, kind, "GET"), "{url} is let through");
        }
        for (page, kind, url) in [
            (RSI, "script", "https://robertsspaceindustries.com/cdn-cgi/challenge-platform/scripts/jsd/main.js"),
            (RSI, "subdocument", "https://challenges.cloudflare.com/turnstile/v0/api.js"),
            (RSI, "script", "https://www.google.com/recaptcha/enterprise.js"),
            (RSI, "script", "https://consent.cookiebot.com/uc.js"),
            (RSI, "image", "https://media.robertsspaceindustries.com/a/source.jpg"),
            (RSI, "xhr", "https://robertsspaceindustries.com/graphql"),
            (UEX, "stylesheet", "https://fonts.googleapis.com/css2?family=Inter"),
            (UEX, "script", "https://ajax.googleapis.com/ajax/libs/jquery/3.6.0/jquery.min.js"),
            (UEX, "xhr", "https://api.uexcorp.space/2.0/commodities"),
            ("https://www.erkul.games/", "xhr", "https://server.erkul.games/live/ships"),
        ] {
            assert!(!filters.block(url, page, kind, "GET"), "{url} is blocked");
        }
    }

    /// More than that it takes none at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn webkit_takes_as_many() {
        let rules: Vec<serde_json::Value> = serde_json::from_slice(&for_webkit().unwrap()).unwrap();
        assert!((100_000..150_000).contains(&rules.len()), "{}", rules.len());
    }
}
