//! A translation by class: for places, ships, missions and so on the player
//! picks the community's text, the game's English or both.

use anyhow::{Context, Result};
use regex::{RegexSet, RegexSetBuilder};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Named in the old app's languages; `keys` are patterns for a key's start,
/// earlier classes first.
const CLASSES: &str = include_str!("classes.json");
/// What no pattern takes.
const OTHERS: &str = "un_class";
/// What only the game has.
const UNTRANSLATED: &str = "un_localization";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    English,
    #[default]
    Translated,
    /// `译文 [English]`
    Both,
    /// `English [译文]`
    EnglishFirst,
    /// On two lines.
    TwoLines,
}

impl Mode {
    pub const ALL: [Self; 5] = [Self::English, Self::Translated, Self::Both, Self::EnglishFirst, Self::TwoLines];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Class {
    pub id: String,
    /// By locale (`zh_CN`, `en`, …).
    names: HashMap<String, String>,
    pub mode: Mode,
    /// Only one text there is.
    pub locked: bool,
    pub keys: Vec<String>,
}

impl Class {
    /// Its name in `locale`, else in English.
    pub fn name(&self, locale: &str) -> &str {
        self.names.get(locale).or_else(|| self.names.get("en")).map_or(&self.id, String::as_str)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Advanced {
    english: HashMap<String, String>,
    translated: HashMap<String, String>,
    pub classes: Vec<Class>,
}

#[derive(Deserialize)]
struct ClassData {
    id: String,
    name: HashMap<String, String>,
    keys: Vec<String>,
}

type Patterns = Vec<(ClassData, RegexSet)>;

fn patterns() -> Result<&'static Patterns> {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    if let Some(patterns) = PATTERNS.get() {
        return Ok(patterns);
    }
    let data: Vec<ClassData> = serde_json::from_str(CLASSES)?;
    let compile = |class: ClassData| -> Result<_> {
        let starts = class.keys.iter().map(|key| format!("^(?:{key})"));
        let set = RegexSetBuilder::new(starts).case_insensitive(true).build()?;
        Ok((class, set))
    };
    let patterns = data.into_iter().map(compile).collect::<Result<_>>()?;
    Ok(PATTERNS.get_or_init(|| patterns))
}

impl Advanced {
    /// Sorts the texts of the game's English global.ini and a translation.
    pub fn new(english: &str, translated: &str) -> Result<Self> {
        let patterns = patterns()?;
        let class = |(data, _): &(ClassData, RegexSet)| {
            let locked = data.id == UNTRANSLATED;
            let mode = if locked { Mode::English } else { Mode::Translated };
            Class { id: data.id.clone(), names: data.name.clone(), mode, locked, keys: Vec::new() }
        };
        let mut classes: Vec<Class> = patterns.iter().map(class).collect();
        let at = |id: &str| patterns.iter().position(|(data, _)| data.id == id);
        let (others, untranslated) = at(OTHERS).zip(at(UNTRANSLATED)).context("classes.json lacks a class")?;

        let (english_keys, english) = read_entries(english);
        let (translated_keys, translated) = read_entries(translated);
        for key in english_keys {
            let class = match translated.contains_key(&key) {
                true => patterns.iter().position(|(_, set)| set.is_match(&key)).unwrap_or(others),
                false => untranslated,
            };
            classes[class].keys.push(key);
        }
        classes[others].keys.extend(translated_keys.into_iter().filter(|key| !english.contains_key(key)));
        classes.retain(|class| !class.keys.is_empty() || ![OTHERS, UNTRANSLATED].contains(&class.id.as_str()));
        Ok(Self { english, translated, classes })
    }

    /// What `key` says under `mode`; the one text there is when the other is
    /// missing.
    pub fn text(&self, key: &str, mode: Mode) -> String {
        let (english, translated) = (self.english.get(key), self.translated.get(key));
        let (Some(english), Some(translated)) = (english, translated) else {
            return english.or(translated).cloned().unwrap_or_default();
        };
        match mode {
            Mode::English => english.clone(),
            Mode::Translated => translated.clone(),
            Mode::Both => format!("{translated} [{english}]"),
            Mode::EnglishFirst => format!("{english} [{translated}]"),
            Mode::TwoLines => format!("{translated}\\n{english}"),
        }
    }

    pub fn class_text(&self, class: &Class) -> String {
        class.keys.iter().map(|key| format!("{key}={}\n", self.text(key, class.mode))).collect()
    }

    /// The translation to install.
    pub fn compose(&self) -> String {
        self.classes.iter().map(|class| self.class_text(class)).collect()
    }

    /// Entries in the game's text and in the translation.
    pub fn counts(&self) -> (usize, usize) {
        (self.english.len(), self.translated.len())
    }
}

/// Every class's id, in order.
pub(super) fn class_ids() -> Result<impl Iterator<Item = &'static str>> {
    Ok(patterns()?.iter().map(|(data, _)| data.id.as_str()))
}

/// The class of a key, whether it is translated or not.
pub(super) fn class_of(key: &str) -> Result<&'static str> {
    Ok(patterns()?.iter().find(|(_, set)| set.is_match(key)).map_or(OTHERS, |(data, _)| data.id.as_str()))
}

/// What the classes are called, by locale.
pub fn class_name(id: &str, locale: &str) -> Option<&'static str> {
    let (data, _) = patterns().ok()?.iter().find(|(data, _)| data.id == id)?;
    data.name.get(locale).or_else(|| data.name.get("en")).map(String::as_str)
}

/// The entries that say something: keys in order, and their texts.
pub(super) fn read_entries(text: &str) -> (Vec<String>, HashMap<String, String>) {
    let mut keys = Vec::new();
    let mut texts = HashMap::new();
    for (key, value) in text.trim_start_matches('\u{feff}').lines().filter_map(|line| line.split_once('=')) {
        let (key, value) = (key.trim(), value.trim());
        if !value.is_empty() && texts.insert(key.to_owned(), value.to_owned()).is_none() {
            keys.push(key.to_owned());
        }
    }
    (keys, texts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGLISH: &str =
        "\u{feff}Stanton1=Hurston\nStanton1_Desc=A planet\nvehicle_NameA=Alpha\nzzz=Odd\nNew_Thing=New\nEmpty=\n";
    const TRANSLATED: &str = "Stanton1=赫斯顿\nstanton1_x=只有译文\nStanton1_Desc=行星\nvehicle_NameA=甲\nzzz=怪\nNew_Thing= \nonly=仅译文\n";

    fn class<'a>(advanced: &'a Advanced, id: &str) -> &'a Class {
        advanced.classes.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("no {id}"))
    }

    #[test]
    fn keys_go_to_the_first_class_that_takes_them() {
        let advanced = Advanced::new(ENGLISH, TRANSLATED).unwrap();
        assert_eq!(class(&advanced, "location").keys, ["Stanton1"]);
        assert_eq!(class(&advanced, "location_opt").keys, ["Stanton1_Desc"]);
        assert_eq!(class(&advanced, "un_class").keys, ["zzz", "stanton1_x", "only"]);
        let untranslated = class(&advanced, "un_localization");
        assert_eq!((&untranslated.keys[..], untranslated.locked), (&["New_Thing".to_owned()][..], true));
        assert_eq!(untranslated.name("zh-CN"), "未汉化");
        assert_eq!(untranslated.name("xx"), "Not Localized");
        let all: usize = advanced.classes.iter().map(|c| c.keys.len()).sum();
        assert_eq!(all, 7);
        assert_eq!(advanced.counts(), (5, 6));
    }

    #[test]
    fn every_mode() {
        let advanced = Advanced::new(ENGLISH, TRANSLATED).unwrap();
        let texts = Mode::ALL.map(|mode| advanced.text("vehicle_NameA", mode));
        assert_eq!(texts, ["Alpha", "甲", "甲 [Alpha]", "Alpha [甲]", "甲\\nAlpha"]);
        // Never an empty text or a "null" where one is missing.
        assert_eq!(Mode::ALL.map(|mode| advanced.text("only", mode)), ["仅译文"; 5]);
        assert_eq!(Mode::ALL.map(|mode| advanced.text("New_Thing", mode)), ["New"; 5]);
    }

    #[test]
    fn composing_has_each_key_once() {
        let mut advanced = Advanced::new(ENGLISH, TRANSLATED).unwrap();
        for class in advanced.classes.iter_mut().filter(|c| c.id == "location") {
            class.mode = Mode::Both;
        }
        let text = advanced.compose();
        assert_eq!(text.lines().count(), 7);
        assert!(text.contains("Stanton1=赫斯顿 [Hurston]\n"));
        assert!(text.contains("New_Thing=New\n"));
    }
}
