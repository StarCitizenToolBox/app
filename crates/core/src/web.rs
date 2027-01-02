//! The translation of web pages that the community keeps, and for which of
//! them each of its lists is. [`crate::api::Api::web_words`] loads them.

use anyhow::Result;
use sctoolbox_web::{Rule, plain};
use std::collections::BTreeMap;

const RSI: &str = "robertsspaceindustries.com";
/// Posts of players have all kinds of words.
const FORUM: &str = "/spectrum";
/// Has a list for itself.
const CONCIERGE: &str = "/account/concierge";

pub type Words = BTreeMap<String, String>;

pub struct List {
    pub file: &'static str,
    /// Its key in `versions.json`.
    pub version: &'static str,
    host: &'static str,
    paths: &'static [&'static str],
    except: &'static [&'static str],
}

const fn rsi(file: &'static str, version: &'static str, paths: &'static [&'static str]) -> List {
    List { file, version, host: RSI, paths, except: &[FORUM] }
}

/// Where two have the same word, the later one counts.
pub const LISTS: [List; 7] = [
    List { except: &[FORUM, CONCIERGE], ..rsi("zh-CN-rsi.json", "rsi", &[]) },
    List { except: &[FORUM, CONCIERGE], ..rsi("addresses.json", "addresses", &[]) },
    rsi("orgs.json", "orgs", &["/orgs", "/citizens", "/account/organization"]),
    rsi("hangar.json", "hangar", &["/account/pledges"]),
    rsi("concierge.json", "concierge", &[CONCIERGE]),
    List { file: "zh-CN-uex.json", version: "uex", host: "uexcorp.space", paths: &[], except: &[] },
    List { file: "zh-CN-dps.json", version: "dps", host: "erkul.games", paths: &[], except: &[] },
];

impl List {
    pub fn rule(&self, words: Words) -> Rule {
        let all = |paths: &[&str]| paths.iter().map(|path| path.to_string()).collect();
        Rule { host: self.host.into(), paths: all(self.paths), except: all(self.except), words }
    }
}

/// What v3 added to the lists itself.
pub fn more() -> Rule {
    let words = [
        ("members", "名成员"),
        ("total recruits:", "总邀请数："),
        ("prospects", "未完成的邀请"),
        ("recruits", "已完成的邀请"),
    ];
    Rule {
        host: RSI.into(),
        paths: ["/orgs", "/citizens", "/account/organization", "/account/referral-program"].map(String::from).into(),
        except: Vec::new(),
        words: words.map(|(word, meaning)| (word.into(), meaning.into())).into(),
    }
}

/// A list as it is on the server: an object with texts.
pub fn read(text: &str) -> Result<Words> {
    let list: BTreeMap<String, serde_json::Value> = serde_json::from_str(text)?;
    let word = |(word, meaning): (String, serde_json::Value)| {
        let (word, meaning) = (plain(&word), meaning.as_str()?.trim().to_owned());
        (!word.is_empty() && !meaning.is_empty()).then_some((word, meaning))
    };
    Ok(list.into_iter().filter_map(word).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sctoolbox_web::words;

    #[test]
    fn each_page_has_its_lists() {
        let list = |list: &List| list.rule(Words::from([(list.version.into(), "x".into())]));
        let rules: Vec<_> = LISTS.iter().map(list).collect();
        let of = |url: &str| words(&rules, url).into_keys().collect::<Vec<_>>();
        assert_eq!(of("https://robertsspaceindustries.com/en/"), ["addresses", "rsi"]);
        assert_eq!(of("https://status.robertsspaceindustries.com/"), ["addresses", "rsi"]);
        assert_eq!(of("https://robertsspaceindustries.com/en/account/pledges?page=2"), ["addresses", "hangar", "rsi"]);
        assert_eq!(of("https://robertsspaceindustries.com/citizens/Name"), ["addresses", "orgs", "rsi"]);
        assert_eq!(of("https://robertsspaceindustries.com/account/concierge"), ["concierge"]);
        assert!(of("https://robertsspaceindustries.com/spectrum/community/SC").is_empty());
        assert_eq!(of("https://uexcorp.space/?set_lang=zh_CN"), ["uex"]);
        assert_eq!(of("https://www.erkul.games/live/calculator"), ["dps"]);
        assert_eq!(words(&[more()], "https://robertsspaceindustries.com/en/orgs/A")["members"], "名成员");
    }

    #[test]
    fn lists_are_read_as_pages_write() {
        let words = read(r#"{" Play\u00a0 Now ": " 立即游玩 ", "": "x", "a": "", "n": 1}"#).unwrap();
        assert_eq!(words, Words::from([("play now".into(), "立即游玩".into())]));
        assert!(read("[]").is_err() && read("<html>").is_err());
    }
}
