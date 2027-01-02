//! What the program and the one that shows web pages, `sctoolbox-web`, tell
//! each other: a JSON object per line, orders to its standard input and reports
//! from its standard output. It ends with the last window, and with its input.
//!
//! It is a program of its own because of what it is linked with on Linux:
//! without WebKitGTK it doesn't start, and the rest has to.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Result, Write};
use std::path::PathBuf;
use url::Url;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Order {
    /// A window that waits for [`Order::Go`]. One that is there comes to the
    /// front instead.
    Open(Open),
    /// Only the first counts.
    Go(Go),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Open {
    /// Tells windows apart.
    pub id: String,
    pub title: String,
    pub texts: Texts,
    /// Where cookies and the like are kept. That of the first counts for all.
    pub data: PathBuf,
}

/// In the player's language.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Texts {
    pub back: String,
    pub forward: String,
    pub reload: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Go {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Report {
    /// The window is there.
    Shown(String),
    /// It can't be: most likely the system has no web engine.
    Failed(String),
}

/// Words for some pages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    /// With all below it: `example.com` is also `www.example.com`.
    pub host: String,
    /// Without the language some sites begin them with. Empty is all.
    pub paths: Vec<String>,
    pub except: Vec<String>,
    /// As [`plain`] writes them.
    pub words: BTreeMap<String, String>,
}

impl Rule {
    fn is_for(&self, host: &str, path: &str) -> bool {
        let below = |folder: &String| {
            path.strip_prefix(folder.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let here = host.strip_suffix(self.host.as_str()).is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
        here && (self.paths.is_empty() || self.paths.iter().any(below)) && !self.except.iter().any(below)
    }
}

/// The words for a page; of the same in several rules the last counts.
pub fn words<'a>(rules: &'a [Rule], page: &str) -> BTreeMap<&'a str, &'a str> {
    let Ok(url) = Url::parse(page) else { return BTreeMap::new() };
    let (host, path) = (url.host_str().unwrap_or_default(), without_language(url.path()));
    let rules = rules.iter().filter(|rule| rule.is_for(host, path));
    rules.flat_map(|rule| rule.words.iter().map(|(word, meaning)| (word.as_str(), meaning.as_str()))).collect()
}

/// `/en/orgs` is `/orgs`.
fn without_language(path: &str) -> &str {
    let Some(rest) = path.strip_prefix('/') else { return path };
    let first = rest.split('/').next().unwrap_or_default();
    let (language, region) = first.split_once('-').unwrap_or((first, "xx"));
    let is_code = |code: &str| code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_alphabetic());
    if is_code(language) && is_code(region) { &rest[first.len()..] } else { path }
}

/// A text as the pages' script looks it up: in small letters, with single
/// spaces.
pub fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Writes an order or a report.
pub fn tell(to: &mut impl Write, what: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(what)?;
    line.push(b'\n');
    to.write_all(&line)?;
    to.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(host: &str, paths: &[&str], except: &[&str], word: &str) -> Rule {
        let all = |paths: &[&str]| paths.iter().map(|path| path.to_string()).collect();
        let words = BTreeMap::from([("word".into(), word.into()), (word.into(), word.into())]);
        Rule { host: host.into(), paths: all(paths), except: all(except), words }
    }

    #[test]
    fn pages_get_the_words_of_every_rule_for_them() {
        let rules = [
            rule("example.com", &[], &["/forum", "/account/vip"], "all"),
            rule("example.com", &["/orgs", "/account/orgs"], &[], "orgs"),
            rule("example.com", &["/account/vip"], &[], "vip"),
        ];
        let of = |url: &str| words(&rules, url).into_keys().collect::<Vec<_>>();
        assert_eq!(of("https://example.com/"), ["all", "word"]);
        assert_eq!(of("https://status.example.com"), ["all", "word"]);
        for url in [
            "https://example.com/orgs",
            "https://example.com/en/orgs/TEST?a=/forum",
            "https://example.com/pt-br/account/orgs#x",
        ] {
            assert_eq!(of(url), ["all", "orgs", "word"], "{url}");
            assert_eq!(words(&rules, url)["word"], "orgs", "the last counts");
        }
        assert_eq!(of("https://example.com/en/account/vip"), ["vip", "word"]);
        assert_eq!(of("https://example.com/orgsx"), ["all", "word"]);
        for url in [
            "https://example.com/en/forum/c/1",
            "https://badexample.com/",
            "https://example.com.evil.net/",
            "about:blank",
            "no",
        ] {
            assert!(of(url).is_empty(), "{url}");
        }
    }

    #[test]
    fn a_language_is_two_letters() {
        for (path, rest) in
            [("/en/x", "/x"), ("/en", ""), ("/en-GB/", "/"), ("/eng/x", "/eng/x"), ("/", "/"), ("/en-x/y", "/en-x/y")]
        {
            assert_eq!(without_language(path), rest, "{path}");
        }
    }

    #[test]
    fn an_order_is_a_line() {
        let go = Go { id: "a".into(), url: "https://a/".into(), rules: vec![rule("a", &[], &[], "两\n行")] };
        let mut line = Vec::new();
        tell(&mut line, &Order::Go(go.clone())).unwrap();
        assert_eq!(line.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(serde_json::from_slice::<Order>(&line).unwrap(), Order::Go(go));
        assert_eq!(plain(" Total\u{a0} Recruits:\n"), "total recruits:");
    }
}
