//! The interface's language.
//!
//! Texts are in `locales/`, one file for each language, by a key that says what
//! they are for: `localization.install`. The build makes a function of each:
//!
//! ```
//! use sctoolbox_ui::i18n::t;
//!
//! t::localization::install(); // "安装"
//! t::downloads::total_size("94 GB"); // "总大小：{size}"
//! t::p4k::files(3); // has plural forms
//! ```
//!
//! `zh-CN.json` is the one that says which texts there are. What another
//! language lacks comes from the next one of its chain, English at the end.
//! A new language is a new file; `tests/catalogues.rs` checks them all.

use intl_pluralrules::{PluralCategory, PluralRuleType, PluralRules};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use unic_langid::LanguageIdentifier;

include!(concat!(env!("OUT_DIR"), "/locales.rs"));

/// A language the interface can be shown in.
pub struct Locale {
    /// BCP 47: `zh-CN`.
    pub id: &'static str,
    /// In the language itself.
    pub name: String,
    pub right_to_left: bool,
    /// Where missing texts come from, as an index in [`locales`].
    fallback: usize,
    /// As [`KEYS`].
    texts: Vec<Option<Text>>,
    plurals: Option<PluralRules>,
}

#[derive(Deserialize)]
pub struct Catalogue {
    /// The language's own name.
    pub name: String,
    #[serde(default)]
    pub right_to_left: bool,
    /// `en` unless said otherwise.
    #[serde(default)]
    pub fallback: Option<String>,
    /// By group and name.
    pub texts: HashMap<String, HashMap<String, Text>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Text {
    One(String),
    /// By CLDR plural category: `one`, `few`, `many`, `other`…
    Plural(HashMap<String, String>),
}

/// By position in [`locales`]; the first until a window asks for another.
static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// The files as they are, by locale.
pub fn catalogues() -> &'static [(&'static str, &'static str)] {
    FILES
}

/// Every text there is, as `group.name`.
pub fn keys() -> &'static [&'static str] {
    KEYS
}

/// Every language there is, the two all others come from first.
pub fn locales() -> &'static [Locale] {
    static LOCALES: OnceLock<Vec<Locale>> = OnceLock::new();
    LOCALES.get_or_init(|| {
        let mut files = FILES.to_vec();
        files.sort_by_key(|(id, _)| (*id != "zh-CN", *id != "en"));
        let load = |(id, json): &(&'static str, &str)| {
            let mut file: Catalogue = serde_json::from_str(json).expect("tests/catalogues.rs reads every catalogue");
            let text =
                |key: &&str| key.split_once('.').and_then(|(group, name)| file.texts.get_mut(group)?.remove(name));
            let texts = KEYS.iter().map(text).collect();
            let fallback = file.fallback.as_deref().unwrap_or("en");
            Locale {
                id,
                name: file.name,
                right_to_left: file.right_to_left,
                fallback: files.iter().position(|(id, _)| *id == fallback).unwrap_or_default(),
                texts,
                plurals: plural_rules(id),
            }
        };
        files.iter().map(load).collect()
    })
}

fn plural_rules(id: &str) -> Option<PluralRules> {
    // The crate knows languages, not every region of them.
    let create = |id: &str| PluralRules::create(id.parse::<LanguageIdentifier>().ok()?, PluralRuleType::CARDINAL).ok();
    create(id).or_else(|| create(id.split('-').next()?))
}

/// `setting` is a locale or empty to follow the system's `preferred` ones.
pub fn set_language(setting: &str, preferred: &[String]) {
    let wanted = [setting].into_iter().filter(|id| !id.is_empty()).chain(preferred.iter().map(String::as_str));
    let mut wanted = wanted.peekable();
    // Nothing known about the system, as in headless runs: the first language.
    let none = if wanted.peek().is_none() { "zh-CN" } else { "en" };
    CURRENT.store(wanted.find_map(find).or_else(|| find(none)).unwrap_or_default(), Ordering::Relaxed);
}

/// The best language for a tag as systems write it: `zh_Hant_HK.UTF-8`.
fn find(tag: &str) -> Option<usize> {
    let tag = tag.split(['.', '@']).next()?.replace('_', "-").to_ascii_lowercase();
    let mut parts = tag.split('-');
    let language = parts.next()?;
    let parts: Vec<&str> = parts.collect();
    let all = locales();
    if let Some(exact) = all.iter().position(|locale| locale.id.eq_ignore_ascii_case(&tag)) {
        return Some(exact);
    }
    if language == "zh" {
        let simplified = parts.contains(&"hans");
        let traditional = !simplified && parts.iter().any(|part| matches!(*part, "hant" | "tw" | "hk" | "mo"));
        let id = if traditional { "zh-TW" } else { "zh-CN" };
        return all.iter().position(|locale| locale.id == id);
    }
    let same = |locale: &Locale| locale.id.split('-').next().is_some_and(|own| own.eq_ignore_ascii_case(language));
    all.iter().position(same)
}

/// The language in use.
pub fn locale() -> &'static Locale {
    let all = locales();
    all.get(CURRENT.load(Ordering::Relaxed)).unwrap_or(&all[0])
}

/// Calls `pick` with the text in the language in use and, while that gives
/// nothing, in those it falls back to.
fn look_up(index: usize, pick: impl Fn(&'static Locale, &'static Text) -> Option<&'static str>) -> &'static str {
    let all = locales();
    let mut locale = locale();
    // A chain can't be longer than the list, even if files point in a circle.
    for _ in 0..all.len() {
        if let Some(found) = locale.texts[index].as_ref().and_then(|text| pick(locale, text)) {
            return found;
        }
        locale = &all[locale.fallback];
    }
    KEYS[index]
}

fn text(index: usize) -> &'static str {
    look_up(index, |_, text| match text {
        Text::One(text) => Some(text),
        Text::Plural(_) => None,
    })
}

/// A text about `n` things, which it names as `{n}`.
fn plural(index: usize, n: u64, values: &[(&str, &dyn Display)]) -> String {
    let text = look_up(index, |locale, text| match text {
        Text::One(text) => Some(text),
        Text::Plural(forms) => {
            let category =
                locale.plurals.as_ref().and_then(|rules| rules.select(n).ok()).unwrap_or(PluralCategory::OTHER);
            forms.get(name(category)).or_else(|| forms.get("other")).map(String::as_str)
        }
    });
    let values: Vec<(&str, &dyn Display)> =
        [("n", &n as &dyn Display)].into_iter().chain(values.iter().copied()).collect();
    fill(text, &values)
}

fn name(category: PluralCategory) -> &'static str {
    match category {
        PluralCategory::ZERO => "zero",
        PluralCategory::ONE => "one",
        PluralCategory::TWO => "two",
        PluralCategory::FEW => "few",
        PluralCategory::MANY => "many",
        PluralCategory::OTHER => "other",
    }
}

/// Puts the values in, in one pass: a value with braces stays as it is.
fn fill(text: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut filled = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let value = after.find('}').and_then(|end| {
            let (_, value) = values.iter().find(|(name, _)| *name == &after[..end])?;
            Some((end, value))
        });
        filled.push_str(&rest[..start]);
        match value {
            Some((end, value)) => {
                filled.push_str(&value.to_string());
                rest = &after[end + 1..];
            }
            None => {
                filled.push('{');
                rest = after;
            }
        }
    }
    filled + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(setting: &str, preferred: &[&str]) -> &'static str {
        let preferred: Vec<String> = preferred.iter().map(|tag| tag.to_string()).collect();
        let wanted = [setting].into_iter().filter(|id| !id.is_empty()).chain(preferred.iter().map(String::as_str));
        let mut wanted = wanted.peekable();
        let none = if wanted.peek().is_none() { "zh-CN" } else { "en" };
        locales()[wanted.find_map(find).or_else(|| find(none)).unwrap()].id
    }

    #[test]
    fn a_language_is_found_however_the_system_writes_it() {
        assert_eq!(chosen("", &[]), "zh-CN");
        assert_eq!(chosen("zh_CN", &["en-US"]), "zh-CN");
        assert_eq!(chosen("", &["zh_CN.UTF-8"]), "zh-CN");
        assert_eq!(chosen("", &["zh-Hant-HK"]), "zh-TW");
        assert_eq!(chosen("", &["zh_TW"]), "zh-TW");
        assert_eq!(chosen("", &["zh-Hans-HK"]), "zh-CN");
        assert_eq!(chosen("", &["ja-JP"]), "ja");
        assert_eq!(chosen("", &["en-GB", "ja"]), "en");
        // Not there yet: the next one the player reads, English at last.
        assert_eq!(chosen("", &["fi-FI", "ru-RU"]), "ru");
        assert_eq!(chosen("", &["fi-FI"]), "en");
    }

    #[test]
    fn values_go_where_the_text_has_them() {
        assert_eq!(fill("{b} 之前 {a}", &[("a", &1), ("b", &"{a}")]), "{a} 之前 1");
        assert_eq!(fill("{unknown} {", &[("a", &1)]), "{unknown} {");
    }

    #[test]
    fn russian_has_its_plural_forms() {
        let rules = plural_rules("ru").unwrap();
        let category = |n: u64| name(rules.select(n).unwrap());
        assert_eq!([1, 2, 5, 11, 21, 22].map(category), ["one", "few", "many", "many", "one", "few"]);
        assert!(plural_rules("zh-TW").is_some());
    }
}
